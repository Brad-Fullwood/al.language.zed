//! .NET bridge for CodeAnalysis API semantic analysis and analyzers.
//!
//! Hosts the .NET CLR in-process via `netcorehost` and communicates with a thin
//! C# bridge DLL using JSON-in/JSON-out over function pointers. No subprocess.
//!
//! Architecture: Rust → netcorehost → Bridge.dll → CodeAnalysis.dll

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::host::DotNetHost;

static NEXT_BRIDGE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// What every bridge value in a process shares. The runtime is loaded once
/// per process and a call that passed its limit keeps running in it, so a new
/// bridge value waits on the same gate and sees the same timeout stamp.
#[derive(Debug)]
pub struct CallState {
    /// One permit. It moves into the blocking closure and is released only
    /// when the runtime call returns, so no second call enters while one runs.
    gate: Arc<tokio::sync::Semaphore>,
    /// Monotonic process seconds of the most recent timeout, 0 for none.
    /// Combined with `TIMEOUT_COOLDOWN`, calls are refused for a while after
    /// a timeout and then let through once the timed out call has returned.
    last_timeout_secs: std::sync::atomic::AtomicU64,
    /// Monotonic process seconds when the running call reached the runtime,
    /// 0 while no call runs.
    busy_since_secs: std::sync::atomic::AtomicU64,
    /// Counts the reports that files under a project folder changed on disk.
    disk_epoch: std::sync::atomic::AtomicU64,
    /// Set once the server receives watched file events. Until then every
    /// request says that files may have changed.
    watched: std::sync::atomic::AtomicBool,
}

impl Default for CallState {
    fn default() -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            last_timeout_secs: std::sync::atomic::AtomicU64::new(0),
            busy_since_secs: std::sync::atomic::AtomicU64::new(0),
            disk_epoch: std::sync::atomic::AtomicU64::new(0),
            watched: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl CallState {
    /// The state the bridge values of this process share.
    fn global() -> Arc<Self> {
        static STATE: std::sync::OnceLock<Arc<CallState>> = std::sync::OnceLock::new();
        Arc::clone(STATE.get_or_init(Arc::default))
    }

    /// Record that a file under a project folder changed on disk, so the next
    /// request of each bridge value lets the runtime list the folder again.
    pub fn note_disk_change(&self) {
        self.disk_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Record that the server receives watched file events, so a request
    /// with no event since the last one tells the runtime to keep its file
    /// list.
    pub fn watch_disk_changes(&self) {
        self.watched
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// [`CallState::note_disk_change`] for the runtime of this process.
pub fn note_disk_change() {
    CallState::global().note_disk_change();
}

/// [`CallState::watch_disk_changes`] for the runtime of this process.
pub fn watch_disk_changes() {
    CallState::global().watch_disk_changes();
}

/// Clears `busy_since_secs` when the runtime call returns or panics.
struct BusyMark<'a>(&'a std::sync::atomic::AtomicU64);

impl<'a> BusyMark<'a> {
    fn start(stamp: &'a std::sync::atomic::AtomicU64) -> Self {
        stamp.store(monotonic_secs(), std::sync::atomic::Ordering::Relaxed);
        Self(stamp)
    }
}

impl Drop for BusyMark<'_> {
    fn drop(&mut self) {
        self.0.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What a bridge value calls: the in process runtime, or a fake in tests.
pub trait BridgeHost: Send {
    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, SemanticError>;
}

impl BridgeHost for DotNetHost {
    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, SemanticError> {
        DotNetHost::call(self, method, params)
    }
}

fn monotonic_secs() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    // Zero is reserved for "no timeout". A monotonic process-relative clock
    // cannot jump backwards when the system clock is adjusted.
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs()
        + 1
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeRequest {
    pub file: PathBuf,
    pub source: String,
    pub analyzers: Vec<String>,
    pub package_cache: PathBuf,
    /// Folder holding the file's `app.json`. With it, the file is compiled
    /// together with every `.al` file of the project and the `app.json`
    /// dependencies, as `alc` would. Without it, the file is compiled alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    /// Editor buffers of other project files. Their text replaces the file on
    /// disk for this analysis. Sent by [`SemanticBridge::analyze`], which
    /// leaves out the text the runtime already holds.
    #[serde(skip)]
    pub open_documents: Vec<OpenDocument>,
}

/// A request for the diagnostics of every file in a project.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeProjectRequest {
    /// Folder holding the project's `app.json`.
    pub project_root: PathBuf,
    pub package_cache: PathBuf,
    pub analyzers: Vec<String>,
    /// Editor buffers whose text replaces the files on disk.
    #[serde(skip)]
    pub open_documents: Vec<OpenDocument>,
}

/// The project a hover or completion request belongs to. With it the bridge
/// answers from the project compilation, which sees the project's other files
/// and its dependencies.
#[derive(Debug, Clone)]
pub struct ProjectContext {
    /// Folder holding the project's `app.json`.
    pub root: PathBuf,
    /// Editor buffers of the project's other files.
    pub open_documents: Vec<OpenDocument>,
}

/// Add a [`ProjectContext`]'s root to a request's parameters. Returns the
/// editor buffers to send with it.
fn add_project<'a>(
    params: &mut serde_json::Value,
    project: Option<&'a ProjectContext>,
) -> Result<&'a [OpenDocument], SemanticError> {
    let Some(project) = project else {
        return Ok(&[]);
    };
    check_documents(&project.open_documents)?;
    params["projectRoot"] = serde_json::Value::String(path_as_utf8(&project.root)?.to_string());
    Ok(&project.open_documents)
}

fn check_documents(documents: &[OpenDocument]) -> Result<(), SemanticError> {
    for document in documents {
        check_text_size(Some(document.source.as_str()))?;
    }
    Ok(())
}

/// An editor buffer sent along with a request. The text is the document
/// store's own, shared and not copied.
#[derive(Debug, Clone)]
pub struct OpenDocument {
    pub file: PathBuf,
    pub source: Arc<String>,
}

/// The error text the runtime answers with when a request names a buffer by
/// a version it does not hold. Keep in step with `Bridge.cs`.
const STALE_OPEN_DOCUMENT: &str = "stale open document";

/// The version of a buffer's text the runtime compares: a 64 bit hash.
fn text_version(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The `openDocuments` list of one request.
struct WireDocuments {
    list: serde_json::Value,
    /// Whether some text was left out because the runtime holds it.
    omitted: bool,
    /// The version of each buffer, recorded as confirmed once the call answers.
    versions: Vec<(PathBuf, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticEntry {
    pub file: PathBuf,
    /// 1-based. 0 for a finding with no location in a source file.
    pub line: u32,
    /// 1-based, in UTF-16 code units.
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub severity: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TypeInfo {
    pub name: String,
    pub kind: String,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompletionItem {
    pub label: String,
    pub kind: String,
    pub detail: Option<String>,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinType {
    pub name: String,
    #[serde(default)]
    pub methods: Vec<BuiltinMethod>,
    #[serde(default)]
    pub enum_values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinMethod {
    pub name: String,
    #[serde(default)]
    pub is_static: bool,
    /// Compiler scope for this overload, which can differ from its siblings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_prem_only: bool,
    /// Inclusive first runtime where this overload reports AL0667.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_since: Option<(u32, u32)>,
    #[serde(default)]
    pub parameters: Vec<MethodParameter>,
    #[serde(default)]
    pub return_type: Option<String>,
    #[serde(default)]
    pub documentation: String,
}

impl BuiltinType {
    /// AL exposes the static methods of these classes without a receiver.
    /// A static flag alone also includes methods like Page.RunModal and
    /// NumberSequence.Exists, which cannot be called as global functions.
    pub fn global_methods(&self) -> impl Iterator<Item = &BuiltinMethod> {
        let methods = match self.name.as_str() {
            "SystemClass" | "DialogClass" | "DatabaseClass" | "SessionClass" | "FileClass"
            | "TextClass" | "SecretTextClass" => self.methods.as_slice(),
            _ => &[],
        };
        methods.iter().filter(|m| m.is_static)
    }
}

impl BuiltinMethod {
    pub fn available_in(&self, target: al_types::app_json::Target) -> bool {
        !self.on_prem_only || target == al_types::app_json::Target::OnPrem
    }

    /// Without a manifest the editor uses the latest toolchain's defaults.
    pub fn deprecated_in(&self, runtime: Option<(u32, u32)>) -> bool {
        self.deprecated_since
            .is_some_and(|since| runtime.is_none_or(|value| value >= since))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodParameter {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub type_name: String,
    #[serde(default)]
    pub is_var: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_optional: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_params: bool,
}

impl std::fmt::Display for MethodParameter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_var {
            write!(f, "var ")?;
        }
        write!(f, "{}: {}", self.name, self.type_name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorCodeInfo {
    pub code: String,
    pub message: String,
    pub severity: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SemanticError {
    #[error("Failed to initialize .NET host: {0}")]
    HostInit(String),

    /// The runtime of this process can not serve a bridge any more. It starts
    /// once per process, so a new bridge value would fail the same way.
    #[error("{0}. Restart the language server to start the .NET runtime again")]
    NeedsNewProcess(String),

    #[error("Bridge not initialized")]
    NotInitialized,

    #[error("RPC response timed out after {0:?}")]
    Timeout(Duration),

    #[error("RPC error (code {code}): {message}")]
    RpcError { code: i32, message: String },

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Bridge Mutex is poisoned -- CLR state may be corrupt after a panic")]
    Poisoned,

    /// The bridge is in a temporary cooldown window after a prior call timed
    /// out or hung. Distinct from `Poisoned` (true mutex poison) so callers
    /// can choose to retry after the cooldown elapses without triggering a
    /// full bridge restart.
    #[error("Bridge in cooldown after recent timeout/hang ({0})")]
    Cooldown(&'static str),

    /// Another call held the bridge for longer than a caller waits. Nothing
    /// is wrong with the bridge, so this does not restart it.
    #[error("Bridge busy with another call for over {0:?}")]
    Busy(Duration),

    /// The caller-supplied document buffer exceeds `MAX_TEXT_BYTES`. Rejected
    /// at the bridge boundary before JSON serialization so a pathologically
    /// large open document can't balloon the bridge's memory footprint.
    #[error("Input document too large ({size} bytes, max {max})")]
    InputTooLarge { size: usize, max: usize },

    /// The analysis target does not end in `.al`. Rejected before the request
    /// is sent, because the bridge analyzes AL source only.
    #[error("target is not an AL file in the project: {}", .0.display())]
    NotAlFile(PathBuf),
}

impl SemanticError {
    /// An interactive query may keep its native answer when another call
    /// holds the bridge or when a timed-out call is still finishing. Builds
    /// and diagnostics must continue to report the compiler failure.
    pub fn is_temporarily_unavailable(&self) -> bool {
        matches!(self, Self::Busy(_) | Self::Cooldown(_) | Self::Timeout(_))
    }
}

/// Maximum size (in bytes) of a caller-supplied unsaved-text buffer accepted by
/// position-based bridge calls (`type_at` / `completions_at`). Buffers larger
/// than this are rejected before JSON serialization to bound the bridge's
/// memory use; a real AL source file is orders of magnitude smaller. This is a
/// transport/resource limit, not an AL language value.
pub const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Reject a caller-supplied unsaved-text buffer that exceeds [`MAX_TEXT_BYTES`].
/// Pulled out of `type_at` / `completions_at` so the boundary check is shared
/// and unit-testable without a live CLR.
fn check_text_size(text: Option<&str>) -> Result<(), SemanticError> {
    if let Some(t) = text {
        if t.len() > MAX_TEXT_BYTES {
            return Err(SemanticError::InputTooLarge {
                size: t.len(),
                max: MAX_TEXT_BYTES,
            });
        }
    }
    Ok(())
}

/// Reject an analysis target whose extension is not `.al` (any case). The
/// check reads only the path, so it runs before any request reaches the bridge.
fn check_al_target(file: &Path) -> Result<(), SemanticError> {
    let is_al = file
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("al"));
    if is_al {
        Ok(())
    } else {
        Err(SemanticError::NotAlFile(file.to_path_buf()))
    }
}

fn path_as_utf8(path: &Path) -> Result<&str, SemanticError> {
    path.to_str().ok_or_else(|| {
        SemanticError::SerializationError(format!(
            "Bridge paths must be valid UTF-8: {}",
            path.display()
        ))
    })
}

pub(crate) fn validate_builtins(types: &[BuiltinType]) -> Result<(), SemanticError> {
    if types.is_empty() {
        return Err(SemanticError::SerializationError(
            "Bridge returned an empty built-in type catalog".to_string(),
        ));
    }
    let mut names = std::collections::HashSet::with_capacity(types.len());
    for ty in types {
        let name = ty.name.trim();
        if name.is_empty() || !names.insert(name.to_lowercase()) {
            return Err(SemanticError::SerializationError(format!(
                "Bridge returned an invalid or duplicate built-in type name: {:?}",
                ty.name
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_error_codes(codes: &[ErrorCodeInfo]) -> Result<(), SemanticError> {
    if codes.is_empty() {
        return Err(SemanticError::SerializationError(
            "Bridge returned an empty error-code catalog".to_string(),
        ));
    }
    let mut names = std::collections::HashSet::with_capacity(codes.len());
    for code in codes {
        let id = code.code.trim();
        if id.is_empty() || code.message.trim().is_empty() || !names.insert(id.to_ascii_uppercase())
        {
            return Err(SemanticError::SerializationError(format!(
                "Bridge returned an invalid or duplicate error code: {:?}",
                code.code
            )));
        }
    }
    Ok(())
}

/// Async bridge to the .NET CodeAnalysis API.
///
/// Uses in-process .NET hosting via `netcorehost`. The .NET runtime is loaded
/// once and stays alive for the lifetime of the bridge. All calls go through
/// function pointers — no subprocess, no JSON-RPC, no stdio.
///
/// Thread-safe: can be shared across tokio tasks via `Arc`. A `std::sync::Mutex`
/// around the host lets one call run at a time, because the CLR response
/// buffer is shared.
pub struct SemanticBridge {
    host: Arc<std::sync::Mutex<Box<dyn BridgeHost>>>,
    state: Arc<CallState>,
    version: String,
    /// The toolchain file the value analyzes with, `None` for a fake host.
    code_analysis: Option<PathBuf>,
    generation: u64,
    /// Set once a call on this value got an answer from the runtime.
    answered: std::sync::atomic::AtomicBool,
    /// The version of each editor buffer the runtime last confirmed. A request
    /// sends the text of a buffer only when its version differs. A new bridge
    /// value starts empty, and a call that fails empties it, unless the call
    /// gate refused it before the runtime saw it.
    confirmed: std::sync::Mutex<std::collections::HashMap<PathBuf, u64>>,
    /// The disk event count the runtime last listed the project folder at,
    /// `u64::MAX` before the first request of this value.
    synced: std::sync::atomic::AtomicU64,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Limit on a whole-project analysis, which compiles and analyzes every file.
const PROJECT_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a call waits for the bridge while another call runs. Longer than
/// [`PROJECT_TIMEOUT`], so a file's pass waits out a project pass.
const QUEUE_WAIT_LIMIT: Duration = Duration::from_secs(660);

/// How long a hover or member completion call waits for the bridge while
/// another call runs. The editor then answers without the bridge instead of
/// waiting behind a project analysis.
const INTERACTIVE_QUEUE_WAIT: Duration = Duration::from_millis(75);

/// A permit of the bridge's one call gate, waiting at most `wait` while
/// another call holds it. [`SemanticError::Busy`] when the wait runs out.
async fn acquire_call_gate(
    call_gate: Arc<tokio::sync::Semaphore>,
    wait: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, SemanticError> {
    match tokio::time::timeout(wait, call_gate.acquire_owned()).await {
        Ok(permit) => permit.map_err(|_| {
            SemanticError::HostInit("semantic bridge call gate was closed".to_string())
        }),
        Err(_) => Err(SemanticError::Busy(wait)),
    }
}

/// Cooldown after a timeout: bridge calls are short-circuited to `Poisoned`
/// for this duration, then we let them through again. A still-hung Mutex
/// will simply re-trip the timeout and reset the cooldown; a transient
/// timeout (slow GC, paging) gets a chance to recover.
const TIMEOUT_COOLDOWN: Duration = Duration::from_secs(60);

/// Outcome of the timeout-cooldown gate (see [`cooldown_gate`]).
///
/// Extracted as a free function over a generic `&Mutex<T>` so the
/// The `try_lock()` race can be exercised deterministically in tests:
/// a test can pre-lock the mutex to model a still-hung CLR call, poison it
/// to model a panicked call, or leave it free — without loading the CLR.
#[derive(Debug)]
enum CooldownDecision {
    Proceed,
    ShortCircuit(SemanticError),
}

/// Pure cooldown-gate decision over the serializing mutex.
///
/// `last_timeout_secs` is the atomic stamp (0 = no recent timeout). `now` is
/// the current monotonic process time in seconds, `cooldown` the cooldown window. The lock
/// is probed via `try_lock()` only once the cooldown has elapsed. As a side
/// effect this updates `last_timeout_secs` exactly as the inline logic did:
/// cleared to 0 when the lock is free (recovered), re-stamped to `now` when
/// the lock is still held or poisoned (extend cooldown).
fn cooldown_gate<T>(
    last_timeout_secs: &std::sync::atomic::AtomicU64,
    host: &std::sync::Mutex<T>,
    call_gate: &tokio::sync::Semaphore,
    now: u64,
    cooldown: Duration,
    method: &str,
) -> CooldownDecision {
    let last = last_timeout_secs.load(std::sync::atomic::Ordering::Relaxed);
    if last == 0 {
        return CooldownDecision::Proceed;
    }
    let elapsed = now.saturating_sub(last);
    if elapsed < cooldown.as_secs() {
        tracing::trace!(
            method,
            elapsed,
            cooldown_secs = cooldown.as_secs(),
            "semantic bridge: short-circuiting (cooldown window)"
        );
        return CooldownDecision::ShortCircuit(SemanticError::Cooldown(
            "cooldown window after timeout",
        ));
    }
    match host.try_lock() {
        Ok(_guard) => match call_gate.try_acquire() {
            Ok(permit) => {
                drop(permit);
                last_timeout_secs.store(0, std::sync::atomic::Ordering::Relaxed);
                tracing::info!(
                    method,
                    elapsed,
                    "semantic bridge: cooldown elapsed, bridge idle — resuming"
                );
                CooldownDecision::Proceed
            }
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                last_timeout_secs.store(now, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    method,
                    elapsed,
                    "semantic bridge: older generation still in flight — extending cooldown"
                );
                CooldownDecision::ShortCircuit(SemanticError::Cooldown(
                    "a call that passed its limit still runs in the .NET runtime. Restart the language server if it does not end",
                ))
            }
            Err(tokio::sync::TryAcquireError::Closed) => CooldownDecision::ShortCircuit(
                SemanticError::HostInit("semantic bridge call gate was closed".to_string()),
            ),
        },
        Err(std::sync::TryLockError::WouldBlock) => {
            last_timeout_secs.store(now, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                method,
                elapsed,
                "semantic bridge: cooldown elapsed but lock STILL held — extending cooldown"
            );
            CooldownDecision::ShortCircuit(SemanticError::Cooldown(
                "a call that passed its limit still runs in the .NET runtime. Restart the language server if it does not end",
            ))
        }
        Err(std::sync::TryLockError::Poisoned(_)) => {
            last_timeout_secs.store(now, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                method,
                "semantic bridge: Mutex poisoned — extending cooldown"
            );
            CooldownDecision::ShortCircuit(SemanticError::Poisoned)
        }
    }
}

impl SemanticBridge {
    /// Initialize the .NET bridge with explicit paths.
    ///
    /// - `code_analysis`: path to `Microsoft.Dynamics.Nav.CodeAnalysis.dll`
    /// - `version`: toolchain version string (used for cache keying)
    ///
    /// The first call loads the CLR in-process. Each call makes a new analysis
    /// state in it, which ends when the value is dropped.
    pub fn new(code_analysis: &Path, version: &str) -> Result<Self, SemanticError> {
        let (bridge_dll, runtime_config) = super::host::find_bridge_dll()?;
        let host = DotNetHost::new(&bridge_dll, &runtime_config, code_analysis)?;
        Ok(
            Self::with_host(Box::new(host), version, CallState::global())
                .with_code_analysis(code_analysis),
        )
    }

    /// Records the toolchain file the host analyzes with.
    pub fn with_code_analysis(mut self, code_analysis: &Path) -> Self {
        self.code_analysis = Some(code_analysis.to_path_buf());
        self
    }

    /// Whether this value analyzes with the toolchain at `code_analysis` in
    /// `version`.
    pub fn serves(&self, code_analysis: &Path, version: &str) -> bool {
        self.version == version && self.code_analysis.as_deref() == Some(code_analysis)
    }

    /// A bridge value over `host`, sharing `state` with the other values that
    /// call the same runtime. Tests pass a fake host and their own state.
    pub fn with_host(host: Box<dyn BridgeHost>, version: &str, state: Arc<CallState>) -> Self {
        Self {
            host: Arc::new(std::sync::Mutex::new(host)),
            state,
            version: version.to_string(),
            code_analysis: None,
            generation: NEXT_BRIDGE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            answered: std::sync::atomic::AtomicBool::new(false),
            confirmed: std::sync::Mutex::default(),
            synced: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }

    /// Whether a request sent at disk event count `epoch` must let the
    /// runtime list the project folder again: no watched events reach the
    /// server, an event came after the last listing, or this value has not
    /// listed yet (a new value after a restart).
    fn disk_changed(&self, epoch: u64) -> bool {
        !self.state.watched.load(std::sync::atomic::Ordering::SeqCst)
            || self.synced.load(std::sync::atomic::Ordering::SeqCst) != epoch
    }

    fn confirmed(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<PathBuf, u64>> {
        self.confirmed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The `openDocuments` list for `documents`. With `full` unset, a buffer
    /// whose version the runtime confirmed goes by version alone.
    fn wire_documents(
        &self,
        documents: &[OpenDocument],
        full: bool,
    ) -> Result<WireDocuments, SemanticError> {
        let confirmed = self.confirmed();
        let mut omitted = false;
        let mut versions = Vec::with_capacity(documents.len());
        let mut list = Vec::with_capacity(documents.len());
        for document in documents {
            let version = text_version(&document.source);
            let known = !full && confirmed.get(&document.file) == Some(&version);
            omitted |= known;
            let mut entry = serde_json::Map::new();
            entry.insert(
                "file".to_string(),
                serde_json::Value::String(path_as_utf8(&document.file)?.to_string()),
            );
            entry.insert(
                "version".to_string(),
                serde_json::Value::String(format!("{version:016x}")),
            );
            if !known {
                entry.insert(
                    "source".to_string(),
                    serde_json::Value::String(document.source.as_str().to_owned()),
                );
            }
            list.push(serde_json::Value::Object(entry));
            versions.push((document.file.clone(), version));
        }
        Ok(WireDocuments {
            list: serde_json::Value::Array(list),
            omitted,
            versions,
        })
    }

    /// A call that carries editor buffers. The text of a buffer the runtime
    /// already holds is left out. When the runtime no longer holds one, the
    /// request is sent again once with every text.
    async fn call_with_documents(
        &self,
        method: &str,
        mut params: serde_json::Value,
        documents: &[OpenDocument],
        queue_wait: Duration,
        timeout: Duration,
    ) -> Result<serde_json::Value, SemanticError> {
        if params.get("projectRoot").is_none() {
            return self
                .call_with_buffers(method, params, documents, queue_wait, timeout)
                .await;
        }
        // Read before the send: an event that arrives while the call runs
        // leaves the count ahead of what the runtime listed.
        let epoch = self
            .state
            .disk_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        params["diskChanged"] = serde_json::Value::Bool(self.disk_changed(epoch));
        let result = self
            .call_with_buffers(method, params, documents, queue_wait, timeout)
            .await;
        match &result {
            Ok(_) => self
                .synced
                .store(epoch, std::sync::atomic::Ordering::SeqCst),
            Err(SemanticError::Busy(_) | SemanticError::Cooldown(_)) => {}
            Err(_) => self
                .synced
                .store(u64::MAX, std::sync::atomic::Ordering::SeqCst),
        }
        result
    }

    async fn call_with_buffers(
        &self,
        method: &str,
        params: serde_json::Value,
        documents: &[OpenDocument],
        queue_wait: Duration,
        timeout: Duration,
    ) -> Result<serde_json::Value, SemanticError> {
        if documents.is_empty() {
            return self
                .call_with_limits(method, params, queue_wait, timeout)
                .await;
        }
        let wire = self.wire_documents(documents, false)?;
        let retry = wire.omitted.then(|| params.clone());
        let result = self
            .send_documents(method, params, wire, queue_wait, timeout)
            .await;
        match (result, retry) {
            (Err(SemanticError::RpcError { message, .. }), Some(params))
                if message.contains(STALE_OPEN_DOCUMENT) =>
            {
                let wire = self.wire_documents(documents, true)?;
                self.send_documents(method, params, wire, queue_wait, timeout)
                    .await
            }
            (result, _) => result,
        }
    }

    async fn send_documents(
        &self,
        method: &str,
        mut params: serde_json::Value,
        wire: WireDocuments,
        queue_wait: Duration,
        timeout: Duration,
    ) -> Result<serde_json::Value, SemanticError> {
        params["openDocuments"] = wire.list;
        let result = self
            .call_with_limits(method, params, queue_wait, timeout)
            .await;
        let mut confirmed = self.confirmed();
        match &result {
            Ok(_) => confirmed.extend(wire.versions),
            // The request did not reach the runtime, so the map still matches it.
            Err(SemanticError::Busy(_) | SemanticError::Cooldown(_)) => {}
            // The runtime may hold other text than the map says, so every
            // buffer goes in full next time.
            Err(_) => confirmed.clear(),
        }
        result
    }

    /// Whether a call on this value got an answer from the runtime. A restart
    /// of a value that never answered counts toward the restart limit.
    pub fn answered(&self) -> bool {
        self.answered.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many seconds the running runtime call has taken so far, `None`
    /// while no call runs. A call that passed its limit still counts here
    /// until it returns.
    pub fn busy_for_secs(&self) -> Option<u64> {
        match self
            .state
            .busy_since_secs
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            since => Some(monotonic_secs().saturating_sub(since)),
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Process-local identity used to ensure a late failure from an older
    /// in-flight call cannot tear down a bridge that another task has already
    /// replaced.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The monotonic process seconds of the most recent timeout, 0 for none.
    /// Every bridge value of the process shares it.
    pub fn last_timeout_secs(&self) -> u64 {
        self.state
            .last_timeout_secs
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn parse_response<T: serde::de::DeserializeOwned>(
        value: serde_json::Value,
    ) -> Result<T, SemanticError> {
        serde_json::from_value(value).map_err(|e| SemanticError::SerializationError(e.to_string()))
    }

    /// Internal: call with timeout on a blocking thread.
    ///
    /// The `std::sync::Mutex` is acquired inside `spawn_blocking` (a sync context)
    /// to serialize concurrent calls — the CLR response buffer is shared and is
    /// not safe to access from multiple threads simultaneously.
    ///
    /// # Timeout behaviour
    ///
    /// The `tokio::time::timeout` wraps `spawn_blocking`. If the timeout fires
    /// **after** `spawn_blocking` has started (i.e. the Mutex is already held),
    /// the blocking task continues running — the timeout does NOT release the
    /// Mutex lock or interrupt the .NET call. The lock will remain held until
    /// the bridge returns or the process exits.
    ///
    /// When the cooldown window elapses, the gate is not released blindly: it
    /// first probes the mutex. If the mutex is still
    /// held (the previous CLR call hasn't returned), we re-stamp
    /// `last_timeout_secs` and keep the gate closed for another
    /// TIMEOUT_COOLDOWN. This prevents an indefinitely-hung CLR call from
    /// being followed by a fresh thundering herd of attempts every 60s.
    async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, SemanticError> {
        self.call_with_timeout(method, params, DEFAULT_TIMEOUT)
            .await
    }

    /// [`Self::call`] with its own limit on the call itself. Waiting for the
    /// bridge, which runs one call at a time, is bounded separately by
    /// `QUEUE_WAIT_LIMIT` and ends in [`SemanticError::Busy`]: a file's pass
    /// queued behind a whole-project pass is not a hung bridge.
    async fn call_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, SemanticError> {
        self.call_with_limits(method, params, QUEUE_WAIT_LIMIT, timeout)
            .await
    }

    /// A bridge call that waits at most `queue_wait` for the call gate and
    /// then at most `timeout` for the call itself.
    async fn call_with_limits(
        &self,
        method: &str,
        params: serde_json::Value,
        queue_wait: Duration,
        timeout: Duration,
    ) -> Result<serde_json::Value, SemanticError> {
        let now = monotonic_secs();
        match cooldown_gate(
            &self.state.last_timeout_secs,
            &self.host,
            &self.state.gate,
            now,
            TIMEOUT_COOLDOWN,
            method,
        ) {
            CooldownDecision::Proceed => {}
            CooldownDecision::ShortCircuit(err) => return Err(err),
        }

        let host = Arc::clone(&self.host);
        let state = Arc::clone(&self.state);
        let method = method.to_string();

        let permit = acquire_call_gate(Arc::clone(&self.state.gate), queue_wait).await?;
        let operation = async move {
            tokio::task::spawn_blocking(move || {
                // Keep the async permit alive in the blocking task. If the
                // outer timeout drops its JoinHandle, the in-flight call still
                // owns the only permit and later callers cannot queue another
                // abandoned CLR invocation behind it.
                let _permit = permit;
                let mut guard = host.lock().map_err(|_| SemanticError::Poisoned)?;
                let _busy = BusyMark::start(&state.busy_since_secs);
                guard.call(&method, params)
            })
            .await
            .map_err(|join_err| {
                SemanticError::HostInit(format!("Bridge call panicked: {join_err}"))
            })?
        };

        let result = tokio::time::timeout(timeout, operation).await;

        match result {
            Ok(inner) => {
                if matches!(inner, Ok(_) | Err(SemanticError::RpcError { .. })) {
                    self.answered
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                inner
            }
            Err(_) => {
                let now = monotonic_secs();
                self.state
                    .last_timeout_secs
                    .store(now, std::sync::atomic::Ordering::Relaxed);
                Err(SemanticError::Timeout(timeout))
            }
        }
    }

    /// Compiler and analyzer diagnostics of every file in a project, as a
    /// build reports them. Runs with a 10 minute limit, since a large
    /// project with several analyzers takes far longer than one file.
    pub async fn analyze_project(
        &self,
        req: AnalyzeProjectRequest,
    ) -> Result<Vec<DiagnosticEntry>, SemanticError> {
        check_documents(&req.open_documents)?;
        let params = serde_json::to_value(&req)
            .map_err(|e| SemanticError::SerializationError(e.to_string()))?;
        let result = self
            .call_with_documents(
                "analyzeProject",
                params,
                &req.open_documents,
                QUEUE_WAIT_LIMIT,
                PROJECT_TIMEOUT,
            )
            .await?;
        Self::parse_response(result)
    }

    pub async fn analyze(
        &self,
        req: AnalyzeRequest,
    ) -> Result<Vec<DiagnosticEntry>, SemanticError> {
        check_al_target(&req.file)?;
        check_text_size(Some(&req.source))?;
        check_documents(&req.open_documents)?;
        let params = serde_json::to_value(&req)
            .map_err(|e| SemanticError::SerializationError(e.to_string()))?;
        let result = self
            .call_with_documents(
                "analyze",
                params,
                &req.open_documents,
                QUEUE_WAIT_LIMIT,
                DEFAULT_TIMEOUT,
            )
            .await?;
        Self::parse_response(result)
    }

    /// Resolve the type of the symbol at the given position.
    ///
    /// **Position contract:** `pos` is `(line, column)` in the same
    /// 0-based UTF-16 coordinate system that LSP uses. The C# bridge's
    /// `LineColToOffset` walks `cur < line` newlines from the start of the
    /// file, then adds `col` directly to the resulting byte offset, so any
    /// off-by-one done on the Rust side will land at the wrong token. Pass
    /// LSP positions through unchanged.
    ///
    /// **Unsaved-text contract:** when `text` is `Some`, the bridge
    /// uses that buffer instead of reading `file` from disk. Pass the
    /// document store's current text for open documents so hover answers
    /// reflect the editor buffer, not the last-saved version.
    pub async fn type_at(
        &self,
        file: &Path,
        pos: (u32, u32),
        text: Option<&str>,
    ) -> Result<Option<TypeInfo>, SemanticError> {
        self.type_at_with_package_cache(file, pos, text, None, None)
            .await
    }

    /// Resolve a type using the current editor buffer and project package
    /// cache. Supplying the package cache lets CodeAnalysis bind symbols from
    /// dependencies instead of constructing an isolated one-file compilation.
    pub async fn type_at_with_package_cache(
        &self,
        file: &Path,
        pos: (u32, u32),
        text: Option<&str>,
        package_cache: Option<&Path>,
        project: Option<&ProjectContext>,
    ) -> Result<Option<TypeInfo>, SemanticError> {
        let file = path_as_utf8(file)?;
        let mut params = serde_json::json!({
            "file": file,
            "line": pos.0,
            "column": pos.1,
        });
        check_text_size(text)?;
        if let Some(t) = text {
            params["text"] = serde_json::Value::String(t.to_string());
        }
        if let Some(cache) = package_cache {
            params["packageCache"] = serde_json::Value::String(path_as_utf8(cache)?.to_string());
        }
        let documents = add_project(&mut params, project)?;
        let result = self
            .call_with_documents(
                "typeAt",
                params,
                documents,
                INTERACTIVE_QUEUE_WAIT,
                DEFAULT_TIMEOUT,
            )
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        let info: TypeInfo = Self::parse_response(result)?;
        Ok(Some(info))
    }

    /// Get completion items at the given position.
    ///
    /// **Position contract:** identical to [`Self::type_at`] — `pos`
    /// is 0-based UTF-16 `(line, column)`, passed through to the C# bridge
    /// without adjustment.
    ///
    /// **Unsaved-text contract:** identical to [`Self::type_at`] —
    /// caller-supplied `text` overrides the disk read.
    pub async fn completions_at(
        &self,
        file: &Path,
        pos: (u32, u32),
        text: Option<&str>,
    ) -> Result<Vec<CompletionItem>, SemanticError> {
        self.completions_at_with_package_cache(file, pos, text, None, None)
            .await
    }

    /// Completion lookup with dependency symbols available from the project
    /// package cache.
    pub async fn completions_at_with_package_cache(
        &self,
        file: &Path,
        pos: (u32, u32),
        text: Option<&str>,
        package_cache: Option<&Path>,
        project: Option<&ProjectContext>,
    ) -> Result<Vec<CompletionItem>, SemanticError> {
        let file = path_as_utf8(file)?;
        let mut params = serde_json::json!({
            "file": file,
            "line": pos.0,
            "column": pos.1,
        });
        check_text_size(text)?;
        if let Some(t) = text {
            params["text"] = serde_json::Value::String(t.to_string());
        }
        if let Some(cache) = package_cache {
            params["packageCache"] = serde_json::Value::String(path_as_utf8(cache)?.to_string());
        }
        let documents = add_project(&mut params, project)?;
        let result = self
            .call_with_documents(
                "completions",
                params,
                documents,
                INTERACTIVE_QUEUE_WAIT,
                DEFAULT_TIMEOUT,
            )
            .await?;
        Self::parse_response(result)
    }

    /// Extract all built-in types and methods from CodeAnalysis.
    ///
    /// Checks disk cache first. On cache miss, calls the bridge and caches the result.
    pub async fn builtin_types(&self) -> Result<Vec<BuiltinType>, SemanticError> {
        if let Some(cached) = super::cache::read_builtins(&self.version) {
            return Ok(cached);
        }

        // This path also serves the first hover and completion. The normal
        // diagnostic queue can be busy compiling an entire project.
        let types = self.read_builtin_types(INTERACTIVE_QUEUE_WAIT).await?;
        super::cache::write_builtins(&self.version, &types);

        Ok(types)
    }

    /// Extract built-in types directly from the loaded CodeAnalysis assembly.
    ///
    /// This bypasses the disk cache for generators and live contract checks
    /// that must prove the current Microsoft DLL is the source of the result.
    pub async fn builtin_types_fresh(&self) -> Result<Vec<BuiltinType>, SemanticError> {
        self.read_builtin_types(QUEUE_WAIT_LIMIT).await
    }

    async fn read_builtin_types(&self, wait: Duration) -> Result<Vec<BuiltinType>, SemanticError> {
        let result = self
            .call_with_limits("builtins", serde_json::Value::Null, wait, DEFAULT_TIMEOUT)
            .await?;
        let types: Vec<BuiltinType> = Self::parse_response(result)?;
        validate_builtins(&types)?;
        Ok(types)
    }

    /// The compiler's property tables: for each place a property list can
    /// stand, the properties allowed there with their value type, value
    /// parser, referenced object kind and enum options, plus the image names
    /// of the Image property. Read from the loaded CodeAnalysis assembly
    /// every time, for the catalog generator.
    pub async fn property_catalog_fresh(&self) -> Result<serde_json::Value, SemanticError> {
        let result = self
            .call("propertyCatalog", serde_json::Value::Null)
            .await?;
        let catalog: serde_json::Value = Self::parse_response(result)?;
        let contexts = catalog
            .get("contexts")
            .and_then(serde_json::Value::as_object)
            .map_or(0, serde_json::Map::len);
        if contexts == 0 {
            return Err(SemanticError::SerializationError(
                "property catalog has no property tables".to_string(),
            ));
        }
        Ok(catalog)
    }

    /// The runtime's counters, for tests: `projectListings` counts how often
    /// a project folder was listed for its `.al` files,
    /// `analyzerInstancesCreated` how many analyzer objects were made, and
    /// `managedHeapBytes` the managed heap after a full collection.
    pub async fn stats(&self) -> Result<serde_json::Value, SemanticError> {
        self.call("stats", serde_json::Value::Null).await
    }

    /// The catalog of the compiler's codes, from the disk cache when it has
    /// one for this version.
    pub async fn error_codes(&self) -> Result<Vec<ErrorCodeInfo>, SemanticError> {
        if let Some(cached) = super::cache::read_error_codes(&self.version) {
            return Ok(cached);
        }

        let result = self.call("errorCodes", serde_json::Value::Null).await?;
        let codes: Vec<ErrorCodeInfo> = Self::parse_response(result)?;
        validate_error_codes(&codes)?;

        super::cache::write_error_codes(&self.version, &codes);

        Ok(codes)
    }

    pub async fn ping(&self) -> Result<(), SemanticError> {
        let result = self.call("ping", serde_json::Value::Null).await?;
        let status = result.get("status").and_then(serde_json::Value::as_str);
        let initialized = result
            .get("initialized")
            .and_then(serde_json::Value::as_bool);
        if status == Some("ok") && initialized == Some(true) {
            Ok(())
        } else {
            Err(SemanticError::SerializationError(format!(
                "Bridge ping returned an unhealthy response: {result}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wait for a held call gate ends in `Busy` after the given limit.
    #[tokio::test]
    async fn a_held_call_gate_ends_the_wait_in_busy() {
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let held = Arc::clone(&gate).acquire_owned().await.unwrap();
        let start = std::time::Instant::now();
        let err = acquire_call_gate(Arc::clone(&gate), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, SemanticError::Busy(wait) if wait == Duration::from_millis(50)));
        assert!(start.elapsed() < Duration::from_secs(30));
        drop(held);
        assert!(acquire_call_gate(gate, Duration::from_millis(50))
            .await
            .is_ok());
    }

    /// A hover call waits at most `INTERACTIVE_QUEUE_WAIT` while another call,
    /// such as a project analysis, holds the bridge.
    #[tokio::test]
    async fn interactive_requests_do_not_queue_behind_a_whole_project_compile() {
        assert!(INTERACTIVE_QUEUE_WAIT <= Duration::from_millis(100));
        // The stub host can be built here. A call that got the gate would
        // fail with NotInitialized instead of Busy.
        #[cfg(not(feature = "semantic"))]
        {
            let gate = Arc::new(tokio::sync::Semaphore::new(1));
            let held = Arc::clone(&gate).acquire_owned().await.unwrap();
            let bridge = SemanticBridge::with_host(
                Box::new(DotNetHost),
                "",
                Arc::new(CallState {
                    gate,
                    ..CallState::default()
                }),
            );
            // Without the interactive limit the call waits QUEUE_WAIT_LIMIT
            // (660 s). The timeout fails it after 30 s instead.
            let err = tokio::time::timeout(
                Duration::from_secs(30),
                bridge.type_at_with_package_cache(
                    Path::new("/app/Codeunit.al"),
                    (0, 0),
                    Some(""),
                    None,
                    None,
                ),
            )
            .await
            .expect("a hover call on a held bridge returns within 30 s")
            .unwrap_err();
            assert!(
                matches!(err, SemanticError::Busy(wait) if wait == INTERACTIVE_QUEUE_WAIT),
                "{err}"
            );
            drop(held);
        }
    }

    #[test]
    fn test_analyze_request_serialization() {
        let req = AnalyzeRequest {
            file: PathBuf::from("/src/MyTable.al"),
            source: "table 50100 MyTable { }".to_string(),
            analyzers: vec!["CodeCop".to_string(), "UICop".to_string()],
            package_cache: PathBuf::from("/packages"),
            project_root: None,
            open_documents: Vec::new(),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["file"], "/src/MyTable.al");
        assert_eq!(json["analyzers"].as_array().unwrap().len(), 2);
        assert!(json.get("packageCache").is_some());
        // A request with no project omits the project fields, so the bridge
        // compiles the file alone.
        assert!(json.get("projectRoot").is_none());
        assert!(json.get("openDocuments").is_none());
    }

    #[test]
    fn test_analyze_request_serializes_the_project() {
        let req = AnalyzeRequest {
            file: PathBuf::from("/app/src/A.al"),
            source: "codeunit 50000 A { }".to_string(),
            analyzers: Vec::new(),
            package_cache: PathBuf::from("/app/.alpackages"),
            project_root: Some(PathBuf::from("/app")),
            open_documents: vec![OpenDocument {
                file: PathBuf::from("/app/src/B.al"),
                source: Arc::new("codeunit 50001 B { }".to_string()),
            }],
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["projectRoot"], "/app");
        // The bridge value adds the buffers, leaving out the text the runtime
        // already holds.
        assert!(json.get("openDocuments").is_none());
    }

    #[test]
    fn test_diagnostic_entry_roundtrip() {
        let entry = DiagnosticEntry {
            file: PathBuf::from("/src/test.al"),
            line: 5,
            column: 1,
            end_line: 5,
            end_column: 20,
            severity: "Warning".to_string(),
            code: "AL0118".to_string(),
            message: "Variable is unused".to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: DiagnosticEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.code, "AL0118");
        assert_eq!(parsed.severity, "Warning");
    }

    #[test]
    fn test_type_info_deserialization() {
        let json = serde_json::json!({
            "name": "Record",
            "kind": "Table",
            "documentation": "Represents a database record."
        });
        let info: TypeInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.name, "Record");
        assert_eq!(info.kind, "Table");
        assert_eq!(info.documentation.unwrap(), "Represents a database record.");
    }

    #[test]
    fn test_type_info_without_documentation() {
        let json = serde_json::json!({
            "name": "Integer",
            "kind": "Primitive",
        });
        let info: TypeInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.name, "Integer");
        assert!(info.documentation.is_none());
    }

    #[test]
    fn test_completion_item_deserialization() {
        let json = serde_json::json!({
            "label": "Message",
            "kind": "Method",
            "detail": "Message(Text)",
            "documentation": "Displays a message to the user."
        });
        let item: CompletionItem = serde_json::from_value(json).unwrap();
        assert_eq!(item.label, "Message");
        assert_eq!(item.kind, "Method");
        assert!(item.detail.is_some());
    }

    #[test]
    fn test_builtin_type_roundtrip() {
        let bt = BuiltinType {
            name: "Text".to_string(),
            methods: vec![
                BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "StrLen".to_string(),
                    parameters: vec![],
                    return_type: Some("Integer".to_string()),
                    documentation: "Returns the length of the string.".to_string(),
                },
                BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "CopyStr".to_string(),
                    parameters: vec![
                        MethodParameter {
                            name: "Position".to_string(),
                            type_name: "Integer".to_string(),
                            is_var: false,
                            ..Default::default()
                        },
                        MethodParameter {
                            name: "Length".to_string(),
                            type_name: "Integer".to_string(),
                            is_var: false,
                            ..Default::default()
                        },
                    ],
                    return_type: Some("Text".to_string()),
                    documentation: "Copies a substring.".to_string(),
                },
            ],
            enum_values: vec![],
        };
        let json = serde_json::to_string(&bt).unwrap();
        let parsed: BuiltinType = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "Text");
        assert_eq!(parsed.methods.len(), 2);
        assert_eq!(parsed.methods[0].name, "StrLen");
        assert_eq!(parsed.methods[1].parameters.len(), 2);
        assert!(!parsed.methods[1].parameters[0].is_var);
    }

    #[test]
    fn test_builtin_type_with_enum_values() {
        let json = r#"{"name":"TextEncoding","methods":[],"enumValues":["MsDos","UTF8","UTF16","Windows"]}"#;
        let parsed: BuiltinType = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.name, "TextEncoding");
        assert_eq!(
            parsed.enum_values,
            vec!["MsDos", "UTF8", "UTF16", "Windows"]
        );
    }

    #[test]
    fn test_error_code_info_roundtrip() {
        let info = ErrorCodeInfo {
            code: "AL0001".to_string(),
            message: "Syntax error".to_string(),
            severity: "Error".to_string(),
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: ErrorCodeInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.code, "AL0001");
    }

    #[test]
    fn test_semantic_error_display() {
        let err = SemanticError::HostInit("dotnet not found".to_string());
        assert_eq!(
            err.to_string(),
            "Failed to initialize .NET host: dotnet not found"
        );

        let err = SemanticError::NotInitialized;
        assert_eq!(err.to_string(), "Bridge not initialized");

        let err = SemanticError::Timeout(Duration::from_secs(30));
        assert_eq!(err.to_string(), "RPC response timed out after 30s");

        let err = SemanticError::RpcError {
            code: -32601,
            message: "Method not found".to_string(),
        };
        assert_eq!(err.to_string(), "RPC error (code -32601): Method not found");

        let err = SemanticError::SerializationError("invalid json".to_string());
        assert_eq!(err.to_string(), "Serialization error: invalid json");
    }

    #[test]
    fn test_semantic_error_io() {
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        let err = SemanticError::IoError(io_err);
        assert!(err.to_string().contains("IO error"));
    }

    #[test]
    fn test_method_parameter_is_var() {
        let param = MethodParameter {
            name: "Result".to_string(),
            type_name: "Text".to_string(),
            is_var: true,
            ..Default::default()
        };
        let json = serde_json::to_value(&param).unwrap();
        assert_eq!(json["isVar"], true);

        let parsed: MethodParameter = serde_json::from_value(json).unwrap();
        assert!(parsed.is_var);
    }

    #[test]
    fn test_analyze_request_empty_analyzers() {
        let req = AnalyzeRequest {
            file: PathBuf::from("test.al"),
            source: String::new(),
            analyzers: vec![],
            package_cache: PathBuf::from(".alpackages"),
            project_root: None,
            open_documents: Vec::new(),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(json["analyzers"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_check_text_size_none_ok() {
        assert!(check_text_size(None).is_ok());
    }

    #[test]
    fn test_check_text_size_small_ok() {
        assert!(check_text_size(Some("codeunit 50000 Foo { }")).is_ok());
    }

    #[test]
    fn test_check_text_size_at_limit_ok() {
        // Exactly MAX_TEXT_BYTES is accepted (the check is strictly greater-than).
        let buf = "a".repeat(MAX_TEXT_BYTES);
        assert!(check_text_size(Some(&buf)).is_ok());
    }

    #[test]
    fn test_check_text_size_over_limit_rejected() {
        let buf = "a".repeat(MAX_TEXT_BYTES + 1);
        match check_text_size(Some(&buf)) {
            Err(SemanticError::InputTooLarge { size, max }) => {
                assert_eq!(size, MAX_TEXT_BYTES + 1);
                assert_eq!(max, MAX_TEXT_BYTES);
            }
            other => panic!("expected InputTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn test_analyze_source_over_limit_rejected() {
        // analyze() guards req.source with check_text_size before serialising
        // the buffer into the CLR call — exactly as type_at/completions_at guard
        // their `text`. Constructing a live SemanticBridge needs the CLR, so we
        // assert the same guard the method applies to its `source` field. An
        // oversized editor buffer (diagnostics.rs feeds unsanitised text here)
        // must be rejected with InputTooLarge, not forwarded to the bridge.
        let req = AnalyzeRequest {
            file: std::path::PathBuf::from("/tmp/Over.al"),
            source: "a".repeat(MAX_TEXT_BYTES + 1),
            analyzers: Vec::new(),
            package_cache: std::path::PathBuf::from("/tmp/.alpackages"),
            project_root: None,
            open_documents: Vec::new(),
        };
        match check_text_size(Some(&req.source)) {
            Err(SemanticError::InputTooLarge { size, max }) => {
                assert_eq!(size, MAX_TEXT_BYTES + 1);
                assert_eq!(max, MAX_TEXT_BYTES);
            }
            other => panic!("expected InputTooLarge for analyze source, got {other:?}"),
        }
        let ok_req = AnalyzeRequest {
            source: "codeunit 50000 Foo { }".to_string(),
            ..req
        };
        assert!(check_text_size(Some(&ok_req.source)).is_ok());
    }

    #[test]
    fn test_input_too_large_error_display() {
        let err = SemanticError::InputTooLarge { size: 99, max: 16 };
        let msg = err.to_string();
        assert!(msg.contains("99"), "message should contain size: {msg}");
        assert!(msg.contains("16"), "message should contain max: {msg}");
    }

    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    const COOLDOWN: Duration = Duration::from_secs(60);

    #[test]
    fn test_cooldown_gate_no_prior_timeout_proceeds() {
        let stamp = AtomicU64::new(0);
        let host = Mutex::new(());
        let gate = tokio::sync::Semaphore::new(1);
        let decision = cooldown_gate(&stamp, &host, &gate, 1_000, COOLDOWN, "typeAt");
        assert!(matches!(decision, CooldownDecision::Proceed));
        assert_eq!(stamp.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_cooldown_gate_inside_window_short_circuits_without_probe() {
        // A timeout fired 10s ago; cooldown is 60s. Still inside the window:
        // short-circuit WITHOUT probing the lock. We prove the lock is never
        // probed by holding it for the duration of the call — a probe would
        // observe WouldBlock and produce the "hung call" message instead.
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());
        let _held = host.lock().unwrap();
        let gate = tokio::sync::Semaphore::new(1);
        let decision = cooldown_gate(&stamp, &host, &gate, 1_010, COOLDOWN, "typeAt");
        match decision {
            CooldownDecision::ShortCircuit(SemanticError::Cooldown(msg)) => {
                assert_eq!(msg, "cooldown window after timeout");
            }
            other => panic!("expected in-window Cooldown, got {other:?}"),
        }
        assert_eq!(stamp.load(Ordering::Relaxed), 1_000);
    }

    #[test]
    fn test_cooldown_gate_elapsed_lock_free_resumes_and_clears() {
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());
        let gate = tokio::sync::Semaphore::new(1);
        let decision = cooldown_gate(&stamp, &host, &gate, 1_070, COOLDOWN, "typeAt");
        assert!(matches!(decision, CooldownDecision::Proceed));
        assert_eq!(stamp.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_cooldown_gate_blocks_call_from_older_generation() {
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());
        let gate = tokio::sync::Semaphore::new(1);
        let _older_call = gate.try_acquire().unwrap();
        let now = 1_070;

        let decision = cooldown_gate(&stamp, &host, &gate, now, COOLDOWN, "typeAt");
        match decision {
            CooldownDecision::ShortCircuit(SemanticError::Cooldown(msg)) => {
                assert!(msg.contains("still runs in the .NET runtime"));
            }
            other => panic!("expected cross-generation Cooldown, got {other:?}"),
        }
        assert_eq!(stamp.load(Ordering::Relaxed), now);
    }

    #[test]
    fn test_cooldown_gate_elapsed_lock_held_extends_cooldown() {
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());
        let _held = host.lock().unwrap();
        let now = 1_070;
        let gate = tokio::sync::Semaphore::new(1);
        let decision = cooldown_gate(&stamp, &host, &gate, now, COOLDOWN, "typeAt");
        match decision {
            CooldownDecision::ShortCircuit(SemanticError::Cooldown(msg)) => {
                assert!(msg.contains("still runs in the .NET runtime"));
            }
            other => panic!("expected hung-lock Cooldown, got {other:?}"),
        }
        assert_eq!(stamp.load(Ordering::Relaxed), now);
    }

    #[test]
    fn test_cooldown_gate_elapsed_lock_poisoned_extends_cooldown() {
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());
        let _ = std::panic::catch_unwind(|| {
            let _g = host.lock().unwrap();
            panic!("poison the mutex");
        });
        assert!(host.is_poisoned(), "mutex should be poisoned by the panic");
        let now = 1_070;
        let gate = tokio::sync::Semaphore::new(1);
        let decision = cooldown_gate(&stamp, &host, &gate, now, COOLDOWN, "typeAt");
        assert!(matches!(
            decision,
            CooldownDecision::ShortCircuit(SemanticError::Poisoned)
        ));
        assert_eq!(stamp.load(Ordering::Relaxed), now);
    }

    #[test]
    fn test_cooldown_gate_held_lock_recovers_after_release() {
        // Full race-recovery sequence on one stamp+mutex pair:
        //  1. cooldown elapsed but lock held -> extend (re-stamp to now)
        //  2. still within the extended window -> short-circuit
        //  3. lock released + window elapsed -> proceed and clear
        let stamp = AtomicU64::new(1_000);
        let host = Mutex::new(());

        {
            let _held = host.lock().unwrap();
            let gate = tokio::sync::Semaphore::new(1);
            let d1 = cooldown_gate(&stamp, &host, &gate, 1_070, COOLDOWN, "typeAt");
            assert!(matches!(d1, CooldownDecision::ShortCircuit(_)));
            assert_eq!(stamp.load(Ordering::Relaxed), 1_070);

            let d2 = cooldown_gate(&stamp, &host, &gate, 1_100, COOLDOWN, "typeAt");
            assert!(matches!(d2, CooldownDecision::ShortCircuit(_)));
        }
        let gate = tokio::sync::Semaphore::new(1);
        let d3 = cooldown_gate(&stamp, &host, &gate, 1_140, COOLDOWN, "typeAt");
        assert!(matches!(d3, CooldownDecision::Proceed));
        assert_eq!(stamp.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_parse_response_ok_maps_through() {
        let value = serde_json::json!({
            "file": "/src/a.al",
            "line": 1,
            "column": 2,
            "endLine": 1,
            "endColumn": 9,
            "severity": "Error",
            "code": "AL0001",
            "message": "boom"
        });
        let parsed: DiagnosticEntry =
            SemanticBridge::parse_response(value).expect("valid payload should decode");
        assert_eq!(parsed.code, "AL0001");
    }

    #[test]
    fn test_parse_response_type_mismatch_is_serialization_error() {
        let value = serde_json::json!({
            "file": "/src/a.al",
            "line": "1",
            "column": 2,
            "endLine": 1,
            "endColumn": 9,
            "severity": "Error",
            "code": "AL0001",
            "message": "boom"
        });
        match SemanticBridge::parse_response::<DiagnosticEntry>(value) {
            Err(SemanticError::SerializationError(msg)) => {
                assert!(!msg.is_empty(), "serde message should be propagated");
            }
            other => panic!("expected SerializationError, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_response_missing_required_field_is_serialization_error() {
        let value = serde_json::json!({
            "file": "/src/a.al",
            "line": 1,
            "column": 2,
            "endLine": 1,
            "endColumn": 9,
            "severity": "Error",
            "code": "AL0001"
        });
        assert!(matches!(
            SemanticBridge::parse_response::<DiagnosticEntry>(value),
            Err(SemanticError::SerializationError(_))
        ));
    }

    #[test]
    fn test_parse_response_vec_of_diagnostics() {
        let value = serde_json::json!([
            {
                "file": "/src/a.al", "line": 1, "column": 2,
                "endLine": 1, "endColumn": 9,
                "severity": "Error", "code": "AL0001", "message": "boom"
            }
        ]);
        let parsed: Vec<DiagnosticEntry> =
            SemanticBridge::parse_response(value).expect("array should decode");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code, "AL0001");
    }

    #[test]
    fn test_method_parameter_display_by_value() {
        let p = MethodParameter {
            name: "Position".to_string(),
            type_name: "Integer".to_string(),
            is_var: false,
            ..Default::default()
        };
        assert_eq!(p.to_string(), "Position: Integer");
    }

    #[test]
    fn test_method_parameter_display_by_reference() {
        let p = MethodParameter {
            name: "Result".to_string(),
            type_name: "Text".to_string(),
            is_var: true,
            ..Default::default()
        };
        assert_eq!(p.to_string(), "var Result: Text");
    }

    #[test]
    fn test_builtin_method_defaults_when_fields_omitted() {
        let value = serde_json::json!({ "name": "StrLen" });
        let m: BuiltinMethod =
            serde_json::from_value(value).expect("sparse method should decode via defaults");
        assert_eq!(m.name, "StrLen");
        assert!(m.parameters.is_empty());
        assert!(m.return_type.is_none());
        assert_eq!(m.documentation, "");
    }

    #[test]
    fn test_method_parameter_defaults_when_fields_omitted() {
        let m: MethodParameter =
            serde_json::from_value(serde_json::json!({})).expect("empty param should decode");
        assert_eq!(m.name, "");
        assert_eq!(m.type_name, "");
        assert!(!m.is_var);
        assert_eq!(m.to_string(), ": ");
    }

    #[test]
    fn test_builtin_type_defaults_when_collections_omitted() {
        let bt: BuiltinType = serde_json::from_value(serde_json::json!({ "name": "Boolean" }))
            .expect("sparse builtin type should decode");
        assert_eq!(bt.name, "Boolean");
        assert!(bt.methods.is_empty());
        assert!(bt.enum_values.is_empty());
    }

    #[test]
    fn test_cooldown_and_poisoned_error_display() {
        let c = SemanticError::Cooldown("hung call still holding the lock");
        assert!(c.to_string().contains("cooldown"), "cooldown display: {c}");
        assert!(c.to_string().contains("hung call still holding the lock"));

        let p = SemanticError::Poisoned;
        assert!(p.to_string().contains("poisoned"), "poisoned display: {p}");
    }

    #[tokio::test]
    async fn analyze_rejects_non_al_target() {
        for name in ["app.json", "Codeunit.txt", "Table.al.bak", "README"] {
            let err = check_al_target(Path::new(name)).unwrap_err();
            assert!(matches!(err, SemanticError::NotAlFile(_)), "{name}: {err}");
            assert!(
                err.to_string().contains("target is not an AL file"),
                "{name}: {err}"
            );
        }
        assert!(check_al_target(Path::new("/app/Table.AL")).is_ok());

        // The stub host cannot start, so a request that got past the check
        // would fail with NotInitialized. Only the stub build can run this.
        #[cfg(not(feature = "semantic"))]
        {
            let bridge = SemanticBridge::with_host(Box::new(DotNetHost), "", Arc::default());
            let req = AnalyzeRequest {
                file: PathBuf::from("/app/Codeunit.txt"),
                source: String::new(),
                analyzers: Vec::new(),
                package_cache: PathBuf::new(),
                project_root: None,
                open_documents: Vec::new(),
            };
            let err = bridge.analyze(req).await.unwrap_err();
            assert!(
                matches!(err, SemanticError::NotAlFile(_)),
                "analyze returned: {err}"
            );
        }
    }

    #[tokio::test]
    async fn analyze_rejects_oversized_open_document() {
        // Stub build only, as in analyze_rejects_non_al_target. A request that
        // got past the size check would fail with NotInitialized instead.
        #[cfg(not(feature = "semantic"))]
        {
            let bridge = SemanticBridge::with_host(Box::new(DotNetHost), "", Arc::default());
            let req = AnalyzeRequest {
                file: PathBuf::from("/app/Codeunit.al"),
                source: "codeunit 50000 Foo { }".to_string(),
                analyzers: Vec::new(),
                package_cache: PathBuf::new(),
                project_root: None,
                open_documents: vec![OpenDocument {
                    file: PathBuf::from("/app/Big.al"),
                    source: Arc::new("a".repeat(MAX_TEXT_BYTES + 1)),
                }],
            };
            let err = bridge.analyze(req).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    SemanticError::InputTooLarge { size, max }
                        if size == MAX_TEXT_BYTES + 1 && max == MAX_TEXT_BYTES
                ),
                "analyze returned: {err}"
            );
        }
    }

    mod shared_call_state {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        const HEALTHY: &str = r#"{"status":"ok","initialized":true}"#;

        /// A host whose calls wait for a release message. It counts the calls
        /// that run at once and reports each call that reaches it.
        struct HeldHost {
            entered: mpsc::Sender<()>,
            release: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
            running: Arc<AtomicUsize>,
            most: Arc<AtomicUsize>,
        }

        impl BridgeHost for HeldHost {
            fn call(
                &mut self,
                _method: &str,
                _params: serde_json::Value,
            ) -> Result<serde_json::Value, SemanticError> {
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                self.entered.send(()).ok();
                let release = self.release.lock().unwrap();
                release.recv_timeout(Duration::from_secs(60)).ok();
                drop(release);
                self.running.fetch_sub(1, Ordering::SeqCst);
                Ok(serde_json::from_str(HEALTHY).unwrap())
            }
        }

        struct Hosts {
            entered: mpsc::Receiver<()>,
            release: mpsc::Sender<()>,
            most: Arc<AtomicUsize>,
            make: Box<dyn Fn() -> Box<dyn BridgeHost>>,
        }

        fn held_hosts() -> Hosts {
            let (entered_tx, entered) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
            let running = Arc::new(AtomicUsize::new(0));
            let most = Arc::new(AtomicUsize::new(0));
            let shared_most = Arc::clone(&most);
            Hosts {
                entered,
                release,
                most,
                make: Box::new(move || {
                    Box::new(HeldHost {
                        entered: entered_tx.clone(),
                        release: Arc::clone(&release_rx),
                        running: Arc::clone(&running),
                        most: Arc::clone(&shared_most),
                    })
                }),
            }
        }

        /// A bridge value made after another one, as a restart makes it,
        /// does not reach the runtime while the first value's call runs.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_second_bridge_value_waits_for_the_running_call() {
            let hosts = held_hosts();
            let state = Arc::new(CallState::default());
            let first = Arc::new(SemanticBridge::with_host(
                (hosts.make)(),
                "",
                Arc::clone(&state),
            ));
            let second = Arc::new(SemanticBridge::with_host(
                (hosts.make)(),
                "",
                Arc::clone(&state),
            ));

            let first_call = tokio::spawn({
                let first = Arc::clone(&first);
                async move { first.ping().await }
            });
            hosts.entered.recv_timeout(Duration::from_secs(30)).unwrap();
            assert!(second.busy_for_secs().is_some(), "the busy time is shared");

            let second_call = tokio::spawn({
                let second = Arc::clone(&second);
                async move { second.ping().await }
            });
            // The second call is queued on the shared gate. A wrong gate would
            // let it reach its host in this time, a right one never does.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                hosts.entered.try_recv().is_err(),
                "the second value reached the runtime while the first call ran"
            );

            hosts.release.send(()).unwrap();
            hosts.release.send(()).unwrap();
            first_call.await.unwrap().unwrap();
            second_call.await.unwrap().unwrap();
            assert_eq!(hosts.most.load(Ordering::SeqCst), 1);
            assert!(first.answered() && second.answered());
            assert_eq!(first.busy_for_secs(), None);
        }

        /// A timeout on one bridge value holds off the next value too, with no
        /// stamp carried over by hand.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_timeout_on_one_bridge_value_holds_off_the_next() {
            let hosts = held_hosts();
            let state = Arc::new(CallState::default());
            let first = SemanticBridge::with_host((hosts.make)(), "", Arc::clone(&state));
            let err = first
                .call_with_limits(
                    "ping",
                    serde_json::Value::Null,
                    QUEUE_WAIT_LIMIT,
                    Duration::from_millis(100),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SemanticError::Timeout(_)), "{err}");
            assert!(!first.answered());

            let second = SemanticBridge::with_host((hosts.make)(), "", Arc::clone(&state));
            let err = second
                .call_with_limits(
                    "ping",
                    serde_json::Value::Null,
                    Duration::from_millis(100),
                    DEFAULT_TIMEOUT,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SemanticError::Cooldown(_)), "{err}");
            hosts.release.send(()).unwrap();
            hosts.entered.recv_timeout(Duration::from_secs(30)).unwrap();
            assert!(
                hosts.entered.try_recv().is_err(),
                "only the call that timed out reached the runtime"
            );
        }
    }

    mod open_document_versions {
        use super::*;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};

        type Requests = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;
        type Held = Arc<std::sync::Mutex<HashMap<String, (String, String)>>>;

        /// A host that keeps the last text per buffer as the runtime does,
        /// and records each request it is sent.
        struct RecordingHost {
            requests: Requests,
            held: Held,
            fail_next: Arc<AtomicBool>,
        }

        impl BridgeHost for RecordingHost {
            fn call(
                &mut self,
                _method: &str,
                params: serde_json::Value,
            ) -> Result<serde_json::Value, SemanticError> {
                self.requests.lock().unwrap().push(params.clone());
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(SemanticError::RpcError {
                        code: -1,
                        message: "the compiler failed".to_string(),
                    });
                }
                let mut held = self.held.lock().unwrap();
                for entry in params["openDocuments"].as_array().into_iter().flatten() {
                    let file = entry["file"].as_str().unwrap().to_string();
                    let version = entry["version"].as_str().unwrap().to_string();
                    match entry["source"].as_str() {
                        Some(text) => {
                            held.insert(file, (version, text.to_string()));
                        }
                        None if held.get(&file).is_some_and(|(known, _)| *known == version) => {}
                        None => {
                            return Err(SemanticError::RpcError {
                                code: -1,
                                message: format!("{STALE_OPEN_DOCUMENT}: {file}"),
                            })
                        }
                    }
                }
                Ok(serde_json::json!([]))
            }
        }

        struct Fixture {
            bridge: SemanticBridge,
            requests: Requests,
            held: Held,
            fail_next: Arc<AtomicBool>,
        }

        fn fixture() -> Fixture {
            let requests = Requests::default();
            let held = Held::default();
            let fail_next = Arc::new(AtomicBool::new(false));
            let host = RecordingHost {
                requests: Arc::clone(&requests),
                held: Arc::clone(&held),
                fail_next: Arc::clone(&fail_next),
            };
            Fixture {
                bridge: SemanticBridge::with_host(Box::new(host), "", Arc::default()),
                requests,
                held,
                fail_next,
            }
        }

        fn documents(texts: &[(&str, &str)]) -> Vec<OpenDocument> {
            texts
                .iter()
                .map(|(file, text)| OpenDocument {
                    file: PathBuf::from(format!("/app/src/{file}.al")),
                    source: Arc::new((*text).to_string()),
                })
                .collect()
        }

        fn request(open_documents: Vec<OpenDocument>) -> AnalyzeRequest {
            AnalyzeRequest {
                file: PathBuf::from("/app/src/Target.al"),
                source: "codeunit 50000 Target { }".to_string(),
                analyzers: Vec::new(),
                package_cache: PathBuf::from("/app/.alpackages"),
                project_root: Some(PathBuf::from("/app")),
                open_documents,
            }
        }

        /// The files whose text request `index` carried.
        fn sent_texts(requests: &Requests, index: usize) -> Vec<String> {
            let requests = requests.lock().unwrap();
            let mut sent: Vec<String> = requests[index]["openDocuments"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry.get("source").is_some())
                .map(|entry| entry["file"].as_str().unwrap().to_string())
                .collect();
            sent.sort();
            sent
        }

        /// Each request copied every open buffer into the request, 1.5 MB for
        /// 30 buffers of 50 KB. A buffer the runtime holds now goes by version.
        #[tokio::test]
        async fn a_buffer_the_runtime_holds_is_sent_by_version() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }"), ("B", "codeunit 2 B { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();
            f.bridge.analyze(request(open)).await.unwrap();
            assert_eq!(sent_texts(&f.requests, 0).len(), 2);
            assert!(
                sent_texts(&f.requests, 1).is_empty(),
                "a request with no edit sent text again"
            );

            let edited = documents(&[
                ("A", "codeunit 1 A { var x: Integer; }"),
                ("B", "codeunit 2 B { }"),
            ]);
            f.bridge.analyze(request(edited)).await.unwrap();
            assert_eq!(
                sent_texts(&f.requests, 2),
                vec!["/app/src/A.al".to_string()]
            );
        }

        /// After a failed call the map may not match what the runtime holds,
        /// so the next request sends every buffer in full.
        #[tokio::test]
        async fn after_a_failed_call_every_buffer_is_sent_in_full() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }"), ("B", "codeunit 2 B { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();
            f.fail_next.store(true, Ordering::SeqCst);
            f.bridge.analyze(request(open.clone())).await.unwrap_err();
            f.bridge.analyze(request(open)).await.unwrap();
            assert_eq!(sent_texts(&f.requests, 2).len(), 2);
        }

        /// A runtime that lost a buffer's text refuses the version, and the
        /// request goes again once with every text, so it never compiles old
        /// text.
        #[tokio::test]
        async fn a_runtime_that_lost_the_text_gets_it_again() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }"), ("B", "codeunit 2 B { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();
            f.held.lock().unwrap().clear();
            f.bridge.analyze(request(open)).await.unwrap();
            assert_eq!(f.requests.lock().unwrap().len(), 3);
            assert!(sent_texts(&f.requests, 1).is_empty());
            assert_eq!(sent_texts(&f.requests, 2).len(), 2);
        }

        /// A request the call gate refused never reached the runtime, so the
        /// runtime still holds the texts confirmed before it and the next
        /// request sends no text.
        #[tokio::test]
        async fn a_request_refused_by_the_gate_keeps_the_confirmed_texts() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();

            // Hold the bridge's one call permit, so the next call waits out its
            // 50 ms queue wait and is refused with Busy.
            let held = Arc::clone(&f.bridge.state.gate)
                .acquire_owned()
                .await
                .unwrap();
            let params = serde_json::to_value(request(open.clone())).unwrap();
            let refused = f
                .bridge
                .call_with_documents(
                    "analyze",
                    params,
                    &open,
                    Duration::from_millis(50),
                    DEFAULT_TIMEOUT,
                )
                .await;
            assert!(
                matches!(refused, Err(SemanticError::Busy(_))),
                "the call was not refused with Busy: {refused:?}"
            );
            drop(held);
            assert_eq!(
                f.requests.lock().unwrap().len(),
                1,
                "the refused call reached the runtime"
            );

            f.bridge.analyze(request(open)).await.unwrap();
            assert_eq!(f.requests.lock().unwrap().len(), 2);
            assert!(
                sent_texts(&f.requests, 1).is_empty(),
                "the request after a refused call sent text again"
            );
        }

        /// A new bridge value starts with no confirmed text, so its first
        /// request carries every text. It shares the state and the runtime
        /// with the value that confirmed the text.
        #[tokio::test]
        async fn a_new_bridge_value_sends_every_text() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();
            assert_eq!(sent_texts(&f.requests, 0).len(), 1);

            let host = RecordingHost {
                requests: Arc::clone(&f.requests),
                held: Arc::clone(&f.held),
                fail_next: Arc::clone(&f.fail_next),
            };
            let restarted =
                SemanticBridge::with_host(Box::new(host), "", Arc::clone(&f.bridge.state));
            restarted.analyze(request(open)).await.unwrap();
            assert_eq!(f.requests.lock().unwrap().len(), 2);
            assert_eq!(sent_texts(&f.requests, 1).len(), 1);
        }

        /// The `diskChanged` flag of request `index`.
        fn disk_changed(requests: &Requests, index: usize) -> serde_json::Value {
            requests.lock().unwrap()[index]["diskChanged"].clone()
        }

        /// With watched events, a request says the files changed only after
        /// an event since the last request that succeeded, and on the first
        /// request of a value.
        #[tokio::test]
        async fn the_disk_flag_follows_watched_events() {
            let f = fixture();
            f.bridge.state.watch_disk_changes();
            let open = documents(&[("A", "codeunit 1 A { }")]);
            for _ in 0..2 {
                f.bridge.analyze(request(open.clone())).await.unwrap();
            }
            assert_eq!(disk_changed(&f.requests, 0), true, "first request");
            assert_eq!(disk_changed(&f.requests, 1), false, "no event since");

            f.bridge.state.note_disk_change();
            f.bridge.analyze(request(open.clone())).await.unwrap();
            f.bridge.analyze(request(open)).await.unwrap();
            assert_eq!(disk_changed(&f.requests, 2), true, "after an event");
            assert_eq!(disk_changed(&f.requests, 3), false, "cleared after success");
        }

        /// A request the runtime failed may have stopped part way through its
        /// listing, so the next one lists the folder again.
        #[tokio::test]
        async fn a_failed_request_sets_the_disk_flag() {
            let f = fixture();
            f.bridge.state.watch_disk_changes();
            let open = documents(&[("A", "codeunit 1 A { }")]);
            f.bridge.analyze(request(open.clone())).await.unwrap();
            f.fail_next.store(true, Ordering::SeqCst);
            assert!(f.bridge.analyze(request(open.clone())).await.is_err());
            f.bridge.analyze(request(open)).await.unwrap();
            let last = f.requests.lock().unwrap().len() - 1;
            assert_eq!(disk_changed(&f.requests, last), true);
        }

        /// Without watched events the server cannot know, so every request
        /// lets the runtime list the folder.
        #[tokio::test]
        async fn without_watched_events_every_request_lists_the_folder() {
            let f = fixture();
            let open = documents(&[("A", "codeunit 1 A { }")]);
            for _ in 0..2 {
                f.bridge.analyze(request(open.clone())).await.unwrap();
            }
            assert_eq!(disk_changed(&f.requests, 1), true);
        }
    }
}
