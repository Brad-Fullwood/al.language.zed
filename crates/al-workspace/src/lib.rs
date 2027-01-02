//! Workspace state container.
//!
//! Per-project documents, symbols, configuration, and semantic state.

use al_syntax::IdentifierText;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod call_graph_reuse;
mod call_rows;
mod compiler_results;
mod dependency_sources;
mod doctor;
mod project_pass_cache;
mod semantic_lifecycle;
mod semantic_project;
mod sent_diagnostics;
mod source_cache;
mod test_results;
mod virtual_documents;

pub use call_rows::IndexedFile;
pub use compiler_results::{CompilerResults, ProjectFindings};
pub use dependency_sources::{
    DependencySourceMemoryStats, DependencySources, PackageSourceSummary,
};
pub use doctor::{doctor, DoctorReport, ProjectInfo, ToolchainInfo};
pub use semantic_lifecycle::{
    analysis_bridge, ensure_builtins_loaded, ensure_error_codes_loaded, fetch_builtins,
    get_or_init_bridge, restart_bridge, restart_bridge_if_current, restart_can_help, set_builtins,
    set_toolchain, shutdown_bridge, MAX_RESTARTS,
};
pub use semantic_project::{project_open_documents, semantic_project_context};
pub use sent_diagnostics::SentDiagnostics;
pub use source_cache::{PackageKey, SourceSummaryCache};
pub use test_results::{
    project_data_dir, prune_project_data_dirs, prune_project_data_dirs_under, PruneReport,
    TestResultStore,
};
pub use virtual_documents::is_virtual_package_file;

use al_project::project::AlProject;
use al_project::toolchain::AlToolchain;
use al_semantic::BuiltinType;
use al_symbols::SymbolIndex;
use dashmap::DashMap;
use serde::Serialize;
use tokio::sync::RwLock;

use al_insight::graph::InsightGraph;
use al_insight::index::CallGraph;
use al_project::config::AlConfig;
use al_semantic::SemanticCache;
use al_source::documents::DocumentStore;
use al_source::file_index::{FileIndex, IndexGap};

/// Callback for surfacing bridge/toolchain notifications to the user.
///
/// In the LSP path this calls `client.show_message`; in the daemon path it logs.
/// Takes only `&str` -- no tower-lsp types in al-workspace.
pub type NotifySink = Arc<dyn Fn(&str) + Send + Sync>;

/// Summary metadata for a loaded symbol package.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PackageInfo {
    /// The manifest's app id; empty for a package without one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub app_id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub object_count: usize,
}

impl From<&al_symbols::model::SymbolPackage> for PackageInfo {
    fn from(package: &al_symbols::model::SymbolPackage) -> Self {
        Self {
            app_id: package.app_id.clone(),
            name: package.name.clone(),
            publisher: package.publisher.clone(),
            version: package.version.clone(),
            object_count: package.object_count,
        }
    }
}

type DependencyFingerprint = Vec<(PathBuf, u64, std::time::SystemTime)>;

/// The workspace generation, the call graph invalidation revision and the
/// dependency package files, from [`Workspace::project_pass_stamp`]. A package
/// load or a daemon file refresh can invalidate the call graph without a new
/// generation, so the generation alone does not say a pass result is current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPassStamp {
    generation: u64,
    call_graph: u64,
    packages: DependencyFingerprint,
}

struct DependencySourceCache {
    /// `(canonical app path, byte length, modified time)` in stable order.
    fingerprint: DependencyFingerprint,
    index: Arc<DependencySources>,
    /// Embedded `.al` files this generation had to skip — one that did not
    /// parse cleanly, or one without an object declaration. Indexing degrades
    /// per file, so a non-zero count is the only signal that dependency-backed
    /// navigation is incomplete; it is kept with the generation rather than
    /// only written to the log.
    skipped_files: usize,
    /// Packages this generation could not index at all, each with the reason.
    /// Their objects are missing from dependency-backed navigation, so the
    /// list travels with the generation rather than only reaching the log.
    skipped_packages: Vec<String>,
}

/// One package's summary and where it came from.
struct LoadedPackageSummary {
    summary: Arc<PackageSourceSummary>,
    /// Read from the summary cache rather than built from the `.app`.
    from_disk: bool,
    /// The package's entry name in the summary cache, which the next garbage
    /// collection must keep. `None` without a cache.
    entry: Option<std::ffi::OsString>,
}

impl LoadedPackageSummary {
    fn built(summary: Arc<PackageSourceSummary>) -> Self {
        Self {
            summary,
            from_disk: false,
            entry: None,
        }
    }
}

/// Live counters for the dependency AL source index build.
///
/// Plain atomics rather than a lock: every reader is a status query that must
/// answer while the build holds the index write lock, which is exactly when a
/// lock-based field would be unreadable.
#[derive(Debug, Default)]
struct DependencySourceProgress {
    /// 0 idle, 1 building, 2 ready, 3 failed. See [`DependencySourceState`].
    state: std::sync::atomic::AtomicU8,
    packages_done: std::sync::atomic::AtomicUsize,
    packages_total: std::sync::atomic::AtomicUsize,
    files_done: std::sync::atomic::AtomicUsize,
    /// Packages read from the summary cache rather than built.
    packages_from_disk: std::sync::atomic::AtomicUsize,
    /// Milliseconds the current or last build has taken.
    elapsed_ms: std::sync::atomic::AtomicU64,
    started_at: std::sync::RwLock<Option<std::time::Instant>>,
}

/// What the dependency source index, or the call graph, is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DependencySourceState {
    /// No query has needed it yet.
    Idle,
    Building,
    Ready,
    Failed,
}

impl DependencySourceState {
    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Building,
            2 => Self::Ready,
            3 => Self::Failed,
            _ => Self::Idle,
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Building => 1,
            Self::Ready => 2,
            Self::Failed => 3,
        }
    }
}

impl DependencySourceProgress {
    fn begin(&self, packages_total: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        if let Ok(mut started) = self.started_at.write() {
            *started = Some(std::time::Instant::now());
        }
        self.packages_total.store(packages_total, Relaxed);
        self.packages_done.store(0, Relaxed);
        self.files_done.store(0, Relaxed);
        self.packages_from_disk.store(0, Relaxed);
        self.elapsed_ms.store(0, Relaxed);
        self.state
            .store(DependencySourceState::Building.code(), Relaxed);
    }

    fn finished_package(&self, files_indexed: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.packages_done.fetch_add(1, Relaxed);
        self.files_done.store(files_indexed, Relaxed);
        self.tick();
    }

    fn indexed_file(&self) {
        self.indexed_files(1);
    }

    fn indexed_files(&self, count: usize) {
        self.files_done
            .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
    }

    fn loaded_package_from_disk(&self) {
        self.packages_from_disk
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn finish(&self, files_indexed: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.files_done.store(files_indexed, Relaxed);
        self.tick();
        self.state
            .store(DependencySourceState::Ready.code(), Relaxed);
    }

    fn tick(&self) {
        let elapsed = self
            .started_at
            .read()
            .ok()
            .and_then(|started| *started)
            .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        self.elapsed_ms
            .store(elapsed, std::sync::atomic::Ordering::Relaxed);
    }

    fn snapshot(&self) -> DependencySourceProgressSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        let state = DependencySourceState::from_code(self.state.load(Relaxed));
        // A running build only writes `elapsed_ms` at package boundaries, and
        // a package can take tens of seconds, so recompute while building.
        let elapsed_ms = if state == DependencySourceState::Building {
            self.started_at
                .read()
                .ok()
                .and_then(|started| *started)
                .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
                .unwrap_or(0)
        } else {
            self.elapsed_ms.load(Relaxed)
        };
        DependencySourceProgressSnapshot {
            state,
            packages_done: self.packages_done.load(Relaxed),
            packages_total: self.packages_total.load(Relaxed),
            files_done: self.files_done.load(Relaxed),
            packages_from_disk: self.packages_from_disk.load(Relaxed),
            elapsed_ms,
        }
    }
}

/// A snapshot of the dependency source index build, for `status` and `diag`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencySourceProgressSnapshot {
    pub state: DependencySourceState,
    pub packages_done: usize,
    pub packages_total: usize,
    /// Files indexed so far. While building this only grows; there is no total
    /// because the file count of a package is not known until it is opened.
    pub files_done: usize,
    /// Packages whose summaries were read from the summary cache instead of
    /// being built from the `.app`.
    pub packages_from_disk: usize,
    pub elapsed_ms: u64,
}

/// Whether the call graph is being built, for `status`.
///
/// The build starts when the dependency source index is ready. On the medium
/// benchmark project the index was ready at 23.5 s and a cold `trace`
/// answered at 35.5 s, so a client that stopped waiting when the index
/// reported ready gave up in the middle of the build.
#[derive(Debug, Default)]
struct CallGraphProgress {
    /// Codes as in [`DependencySourceState`]. `ready` means the last build
    /// finished: an edit since then makes the next query build again.
    state: std::sync::atomic::AtomicU8,
    /// Milliseconds the last finished build took.
    elapsed_ms: std::sync::atomic::AtomicU64,
    started_at: std::sync::RwLock<Option<std::time::Instant>>,
}

impl CallGraphProgress {
    fn begin(&self) -> CallGraphBuildMark<'_> {
        if let Ok(mut started) = self.started_at.write() {
            *started = Some(std::time::Instant::now());
        }
        self.state.store(
            DependencySourceState::Building.code(),
            std::sync::atomic::Ordering::Relaxed,
        );
        CallGraphBuildMark {
            progress: self,
            succeeded: false,
        }
    }

    fn elapsed_now(&self) -> u64 {
        self.started_at
            .read()
            .ok()
            .and_then(|started| *started)
            .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }

    fn snapshot(&self) -> CallGraphProgressSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        let state = DependencySourceState::from_code(self.state.load(Relaxed));
        let elapsed_ms = if state == DependencySourceState::Building {
            self.elapsed_now()
        } else {
            self.elapsed_ms.load(Relaxed)
        };
        CallGraphProgressSnapshot { state, elapsed_ms }
    }
}

/// Ends a call graph build in [`CallGraphProgress`] when dropped: `failed`
/// unless [`Self::succeeded`] ran, so an error or a panic in the build does
/// not leave `status` reporting `building`.
struct CallGraphBuildMark<'a> {
    progress: &'a CallGraphProgress,
    succeeded: bool,
}

impl CallGraphBuildMark<'_> {
    fn succeeded(mut self) {
        self.succeeded = true;
    }
}

impl Drop for CallGraphBuildMark<'_> {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.progress
            .elapsed_ms
            .store(self.progress.elapsed_now(), Relaxed);
        let state = if self.succeeded {
            DependencySourceState::Ready
        } else {
            DependencySourceState::Failed
        };
        self.progress.state.store(state.code(), Relaxed);
    }
}

/// A snapshot of the call graph build, for `status`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallGraphProgressSnapshot {
    pub state: DependencySourceState,
    /// Milliseconds the running build has taken so far, or the last one took.
    pub elapsed_ms: u64,
}

/// A synchronization failure that makes workspace state unsafe to inspect.
///
/// Rust lock poisoning means a writer panicked while it held the lock. Query
/// paths must not reuse the possibly half-written value or translate it into an
/// empty/healthy-looking response. Full cache invalidation is the one exception:
/// it overwrites the protected value without reading it and clears the poison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceStateError {
    #[error("workspace state lock '{component}' is poisoned")]
    Poisoned { component: &'static str },
}

impl WorkspaceStateError {
    fn poisoned(component: &'static str) -> Self {
        Self::Poisoned { component }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DependencySourceError {
    #[error(transparent)]
    State(#[from] WorkspaceStateError),
    #[error("failed to inspect loaded symbol package '{}': {source}", path.display())]
    InspectPackage {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to index embedded source in loaded package '{}': {source}", path.display())]
    IndexPackage {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to extract embedded source from loaded package '{}': {source}", path.display())]
    ExtractPackage {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum CallGraphBuildError {
    #[error(transparent)]
    DependencySource(#[from] DependencySourceError),
    #[error(transparent)]
    SourceGraph(#[from] al_insight::calls::SourceGraphError),
    #[error(transparent)]
    State(#[from] WorkspaceStateError),
}

#[cfg(test)]
pub(crate) type BridgeFactory =
    Box<dyn Fn() -> Result<al_semantic::SemanticBridge, al_semantic::SemanticError> + Send + Sync>;

/// ## Lock strategy
///
/// Two RwLock flavors are used intentionally:
/// - `tokio::sync::RwLock` -- fields written in async contexts that hold the lock
///   across `.await` points: `toolchain`, `project`, `semantic`, `config`.
/// - `std::sync::RwLock` -- fields accessed from sync query code only:
///   `builtins`, `package_info`, `semantic_cache`, `insight_graph`.
///   Using `tokio::sync` here would require `.await` in every sync query caller.
///
/// Never hold a `std::sync::RwLock` guard across an `.await` -- that deadlocks
/// the tokio executor.
pub struct Workspace {
    /// Open document management with rope-based text and parse tree caching.
    pub documents: Arc<DocumentStore>,
    /// Symbol index for .alpackages and workspace objects.
    pub symbols: Arc<SymbolIndex>,
    pub toolchain: Arc<RwLock<Option<AlToolchain>>>,
    /// Discovered AL project (app.json manifest, packages).
    pub project: RwLock<Option<AlProject>>,
    /// What [`refresh_project_files`] last read into `project` and the
    /// symbol index. The lock also makes refreshes run one at a time.
    project_file_stamps: tokio::sync::Mutex<ProjectFileStamps>,
    /// .NET semantic bridge for CodeAnalysis features.
    pub semantic: Arc<RwLock<Option<al_semantic::SemanticBridge>>>,
    /// Serializes lazy initialization and restart so concurrent requests cannot
    /// initialize multiple in-process CLR bridge generations.
    semantic_lifecycle_lock: Arc<tokio::sync::Mutex<()>>,
    pub file_index: Arc<FileIndex>,
    /// The directory the daemon was started for, which its per-request refresh
    /// scans when the workspace has no app.json project.
    pub scan_root: std::sync::OnceLock<PathBuf>,
    /// The start, root and published generation of the last daemon scan.
    /// Callers hold the generation write lock through document publication.
    last_scan: std::sync::Mutex<Option<(std::time::Instant, PathBuf, u64)>>,
    /// Serializes publication of a fully staged source/package/project
    /// generation. LSP request handlers hold a read guard while querying; a
    /// reindex holds the write guard only for the final in-memory swap.
    pub generation_lock: tokio::sync::RwLock<()>,
    /// Held by every diagnostics publish around its "is the input still
    /// current" check and its send, and by the clear a document close sends.
    /// So a report checked before a close reaches the client before the
    /// close's clear, without holding edits behind client I/O. It holds what
    /// the project pass last sent, which a holder that sends anything else
    /// for a URI forgets.
    pub diagnostic_publication: tokio::sync::Mutex<SentDiagnostics>,
    /// Monotonic publication revision used by operations that stage work under
    /// a read guard and then upgrade by reacquiring the write lock.
    pub generation_revision: std::sync::atomic::AtomicU64,
    /// Monotonic revision of the *package* generation: the loaded project, its
    /// resolved `.app` set and the symbol index built from them.
    ///
    /// Separate from [`generation_revision`](Self::generation_revision), which
    /// every keystroke bumps. Staging a package generation takes seconds on a
    /// real project, so a loop that retried whenever the source generation
    /// moved never converged while the user typed. Nothing a document edit
    /// does invalidates a package generation, so those loops key on this.
    pub package_revision: std::sync::atomic::AtomicU64,
    /// Merged workspace configuration (settings from client + project defaults).
    pub config: RwLock<AlConfig>,
    /// Builtins loaded once at init, read-only afterward.
    pub builtins: Arc<std::sync::RwLock<Arc<Vec<BuiltinType>>>>,
    /// The compiler's error codes by code, for the `errorCodes` method.
    pub error_codes: DashMap<String, al_semantic::ErrorCodeInfo>,
    /// Number of times the semantic bridge has been restarted (capped at MAX_RESTARTS).
    pub bridge_restart_count: Arc<std::sync::atomic::AtomicU32>,
    /// Builds the bridge value in tests instead of loading the runtime.
    #[cfg(test)]
    pub(crate) bridge_factory: std::sync::OnceLock<BridgeFactory>,
    /// One-shot guard for user-visible initialization failure notifications.
    pub semantic_init_failure_reported: Arc<std::sync::atomic::AtomicBool>,
    pub package_info: std::sync::RwLock<Vec<PackageInfo>>,
    package_diagnostics: std::sync::RwLock<PackageDiagnostics>,
    /// The packages of the published generation that could not be read.
    pub package_load_failures: std::sync::RwLock<Vec<al_symbols::PackageLoadFailure>>,
    /// In-memory cache of builtin types indexed by name for O(1) lookups.
    pub semantic_cache: Arc<std::sync::RwLock<SemanticCache>>,
    /// The daemon's native debug session. Its methods take `&mut self`, so each
    /// debug command holds this lock across its Business Central call. Each such
    /// call ends at the SignalR invoke timeout, and nothing it awaits takes this
    /// lock. It is shared so `debug start` can run a task that handles BC's
    /// bind callback as it arrives.
    pub debug_session:
        std::sync::Arc<tokio::sync::Mutex<Option<al_dap::native_debug::NativeDebugSession>>>,
    /// Optional callback for user-visible notifications (bridge failures, etc.).
    ///
    /// Set by al-lsp after workspace construction. In the LSP path the closure
    /// calls `client.show_message`; in the daemon path it logs. Not set in tests.
    pub notify_sink: std::sync::OnceLock<NotifySink>,
    /// What the project's own settings files asked for and did not get,
    /// because the project root is not trusted. `None` inside the `OnceLock`
    /// means nothing was ignored. Reported by `doctor` and by the MCP
    /// server's first tool result so the message is not only in a log.
    pub trust_advisory: std::sync::OnceLock<Option<String>>,
    /// Cached insight graph, built lazily and invalidated when packages reload.
    /// Private — access via `get_or_build_insight_graph()` / `invalidate_insight_graph()`
    /// only, so the DCL build path and the `call_graph → insight_graph` lock-ordering
    /// invariant cannot be bypassed from outside the module.
    insight_graph: std::sync::RwLock<Option<Arc<InsightGraph>>>,
    /// Cached call graph. Built lazily after insight graph; invalidated with it.
    /// Private; access via `get_or_build_call_graph()` only.
    call_graph: std::sync::RwLock<Option<CallGraph>>,
    /// Exact dependency-source generation used to build `call_graph`.
    ///
    /// A cached graph is reusable only while this equals the current package
    /// fingerprint. Keeping the association explicit prevents a deleted,
    /// replaced, or corrupt `.app` from being hidden by a previously successful
    /// graph build.
    call_graph_dependency_fingerprint: std::sync::RwLock<Option<DependencyFingerprint>>,
    /// Serialises concurrent call-graph builds so two callers can't waste CPU
    /// running the (100-200ms) build twice. *Not* the data lock — readers and
    /// the build itself don't take this; only the slow-path build acquires it.
    /// Without this, the slow path would have to hold the `call_graph` write
    /// lock for the whole build, blocking every reader during initial warmup.
    call_graph_build_lock: std::sync::Mutex<()>,
    /// Monotonic count of insight-graph invalidations.
    ///
    /// A build reads the file index over 100-200 ms without holding a data
    /// lock, so an edit can land between the read and the publication. Each
    /// graph is published tagged with the counter value read before the build
    /// started, and a cached graph is a hit only while its tag still equals
    /// the counter, so a graph that missed a concurrent edit is rebuilt on the
    /// next query instead of standing in for the current one.
    insight_invalidation_revision: std::sync::atomic::AtomicU64,
    /// Monotonic count of call-graph invalidations. Bumped by both
    /// invalidators, since dropping the insight graph drops the call graph.
    call_invalidation_revision: std::sync::atomic::AtomicU64,
    /// The invalidation revision `insight_graph` was built from.
    insight_graph_revision: std::sync::RwLock<Option<u64>>,
    /// The invalidation revision `call_graph` was built from.
    call_graph_revision: std::sync::RwLock<Option<u64>>,
    /// Summarized Microsoft/third-party object sources extracted from loaded
    /// `.app` packages. The fingerprint makes this cache independent from
    /// ordinary workspace-file graph invalidation while still rebuilding after
    /// package download/replacement.
    dependency_source_index: std::sync::RwLock<Option<DependencySourceCache>>,
    /// Set while a caller builds the dependency source index in the
    /// background, so one build runs at a time.
    dependency_source_build_claimed: std::sync::atomic::AtomicBool,
    /// Where package summaries are kept between daemon starts. Unset, the
    /// index is built from the packages every time.
    source_summary_cache: std::sync::OnceLock<SourceSummaryCache>,
    /// How far the dependency source index has got.
    ///
    /// The build takes about a minute on Base Application and every method
    /// that needs it blocks until it finishes. Without a progress signal the
    /// caller's only observation is a timeout, and the natural response to a
    /// timeout is a retry into the next one.
    dependency_source_progress: DependencySourceProgress,
    /// Whether the call graph build is running, readable while it runs.
    call_graph_progress: CallGraphProgress,
    /// Whole-project pass results of the current generation. See
    /// [`cached_project_pass`](Self::cached_project_pass).
    project_pass_cache: project_pass_cache::ProjectPassCache,
    /// How many times the call graph has actually been built.
    ///
    /// Exists so single-flight is testable: a cold build is 86 s on a project
    /// with Base Application, and concurrent or retried callers running their
    /// own copy of it is the difference between one wait and several.
    call_graph_builds: std::sync::atomic::AtomicU64,
    /// The last full call graph build, reused after body edits.
    call_graph_reuse: call_graph_reuse::CallGraphReuse,
    /// Active profiler session loaded from a `.alcpuprofile` file.
    ///
    /// When a profile is loaded the hints are stored here so that `code_lens`
    /// can add timing/hit-count lenses alongside the reference-count lenses.
    /// `None` means no profile is active.
    pub profiler_session: std::sync::RwLock<Option<al_types::ProfilerSession>>,
    /// Accumulated test results from the last (or current) test run.
    ///
    /// Uses `std::sync::RwLock` (not `tokio::sync::RwLock`) so sync query code
    /// can access it without `.await`. Wrapped in `Arc` so multiple async
    /// tasks (daemon dispatchers, code-lens queries) can share the underlying
    /// store cheaply without cloning records.
    pub test_results: std::sync::RwLock<Option<std::sync::Arc<crate::TestResultStore>>>,
    /// Set of file paths that received `al-compiler` diagnostics in the
    /// most recent `al.compile` run. Used by the LSP `al.compile` handler
    /// to clear stale diagnostics: any file in this set absent from the
    /// new compile result needs an empty (or syntax-only) republish so
    /// the editor squiggles disappear after a clean rebuild.
    pub last_compile_affected: tokio::sync::Mutex<std::collections::HashSet<String>>,
    /// Reference counts behind the code-lens "N references" titles.
    ///
    /// Building them walks every workspace file, so a fresh build per
    /// `textDocument/codeLens` made the lens cost proportional to the project
    /// on every document open. The entry is reusable only while both its
    /// generation and its document match.
    pub code_lens_reference_counts: std::sync::RwLock<Option<CodeLensReferenceCounts>>,
    /// Results of the workspace-wide native diagnostic passes, read and
    /// written by `al-analysis` (its `queries::diagnostics` module), which
    /// keys them to the generation. Type erased because `al-analysis` depends
    /// on this crate.
    pub native_diagnostics_cache:
        std::sync::Mutex<Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>>,
}

/// The stamps of the project files a long running process keeps in memory,
/// taken when it last read them.
#[derive(Debug, Default)]
struct ProjectFileStamps {
    /// The [`project_files_fingerprint`](al_project::project::project_files_fingerprint)
    /// of `app.json` and the debug configuration files. `None` until the
    /// first refresh, which reads them whatever they hold.
    files: Option<u64>,
    /// The [`package_folders_fingerprint`](al_project::project::package_folders_fingerprint)
    /// taken before the loaded packages were listed. `None` when no package
    /// set was loaded under a stamp, and the first refresh then records one
    /// and leaves the symbol index as it is.
    packages: Option<u64>,
    /// A manifest edit can invalidate the index even when no .app moved.
    dependencies_changed: bool,
}

/// Cached code-lens reference counts, keyed to the generation and document
/// they were computed for.
pub struct CodeLensReferenceCounts {
    /// [`Workspace::generation_revision`] at build time.
    pub generation: u64,
    /// The `current_uri` the counts were built for. The open document's own
    /// text takes part in the count, so counts built for another document are
    /// not reusable.
    pub document: String,
    /// `(uri, line, character)` of a canonical declaration -> distinct call
    /// sites binding to it.
    pub counts: Arc<std::collections::HashMap<(String, u32, u32), usize>>,
}

impl Workspace {
    pub fn new() -> Self {
        Self {
            documents: Arc::new(DocumentStore::new()),
            symbols: Arc::new(SymbolIndex::new()),
            toolchain: Arc::new(RwLock::new(None)),
            project: RwLock::new(None),
            project_file_stamps: tokio::sync::Mutex::new(ProjectFileStamps::default()),
            scan_root: std::sync::OnceLock::new(),
            last_scan: std::sync::Mutex::default(),
            semantic: Arc::new(RwLock::new(None)),
            semantic_lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
            file_index: Arc::new(FileIndex::new()),
            generation_lock: tokio::sync::RwLock::new(()),
            diagnostic_publication: tokio::sync::Mutex::default(),
            generation_revision: std::sync::atomic::AtomicU64::new(0),
            package_revision: std::sync::atomic::AtomicU64::new(0),
            config: RwLock::new(AlConfig::default()),
            builtins: Arc::new(std::sync::RwLock::new(Arc::new(Vec::new()))),
            error_codes: DashMap::new(),
            bridge_restart_count: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            #[cfg(test)]
            bridge_factory: std::sync::OnceLock::new(),
            semantic_init_failure_reported: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            package_info: std::sync::RwLock::new(Vec::new()),
            package_diagnostics: Default::default(),
            package_load_failures: std::sync::RwLock::new(Vec::new()),
            semantic_cache: Arc::new(std::sync::RwLock::new(SemanticCache::new())),
            debug_session: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            notify_sink: std::sync::OnceLock::new(),
            trust_advisory: std::sync::OnceLock::new(),
            insight_graph: std::sync::RwLock::new(None),
            call_graph: std::sync::RwLock::new(None),
            call_graph_dependency_fingerprint: std::sync::RwLock::new(None),
            call_graph_build_lock: std::sync::Mutex::new(()),
            insight_invalidation_revision: std::sync::atomic::AtomicU64::new(0),
            call_invalidation_revision: std::sync::atomic::AtomicU64::new(0),
            insight_graph_revision: std::sync::RwLock::new(None),
            call_graph_revision: std::sync::RwLock::new(None),
            dependency_source_index: std::sync::RwLock::new(None),
            dependency_source_build_claimed: std::sync::atomic::AtomicBool::new(false),
            source_summary_cache: std::sync::OnceLock::new(),
            dependency_source_progress: DependencySourceProgress::default(),
            call_graph_progress: CallGraphProgress::default(),
            project_pass_cache: project_pass_cache::ProjectPassCache::default(),
            call_graph_builds: std::sync::atomic::AtomicU64::new(0),
            call_graph_reuse: call_graph_reuse::CallGraphReuse::default(),
            profiler_session: std::sync::RwLock::new(None),
            test_results: std::sync::RwLock::new(None),
            last_compile_affected: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            code_lens_reference_counts: std::sync::RwLock::new(None),
            native_diagnostics_cache: std::sync::Mutex::new(None),
        }
    }

    /// A read-only analysis view for another app in the same editor session.
    /// The compiler has a single lifecycle. Its project context, like native
    /// lookups, must come from this view. Derived package caches stay local.
    pub fn project_view(
        &self,
        project: AlProject,
        symbols: Arc<SymbolIndex>,
        mut config: AlConfig,
    ) -> Self {
        // The bridge takes a single path. Resolve relative settings at the
        // owning app, just as apply_symbol_settings did for native queries.
        config.package_cache_path = Some(project.packages_dir.clone());
        Self {
            project: RwLock::new(Some(project)),
            symbols,
            file_index: Arc::clone(&self.file_index),
            notify_sink: self.notify_sink.clone(),
            documents: Arc::clone(&self.documents),
            toolchain: Arc::clone(&self.toolchain),
            semantic: Arc::clone(&self.semantic),
            semantic_lifecycle_lock: Arc::clone(&self.semantic_lifecycle_lock),
            config: RwLock::new(config),
            builtins: Arc::clone(&self.builtins),
            bridge_restart_count: Arc::clone(&self.bridge_restart_count),
            semantic_init_failure_reported: Arc::clone(&self.semantic_init_failure_reported),
            semantic_cache: Arc::clone(&self.semantic_cache),
            ..Self::new()
        }
    }

    /// Current monotonic revision of the published workspace generation.
    #[inline]
    pub fn generation_revision(&self) -> u64 {
        self.generation_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Mark a source, symbol, project, or configuration mutation as visible.
    ///
    /// Optimistic long-running operations snapshot this value, do blocking
    /// work without holding [`generation_lock`](Self::generation_lock), and
    /// publish only when the revision still matches.
    #[inline]
    pub fn mark_generation_changed(&self) {
        self.generation_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Current monotonic revision of the published package generation.
    #[inline]
    pub fn package_revision(&self) -> u64 {
        self.package_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Mark the project, its `.app` set or the symbol index as replaced. Every
    /// caller also calls [`mark_generation_changed`](Self::mark_generation_changed),
    /// since a new package generation is a new source generation too.
    #[inline]
    pub fn mark_package_generation_changed(&self) {
        self.package_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Replace the complete package inventory for a published generation:
    /// the loaded packages, and the ones that could not be read.
    ///
    /// The inventory is derived from the validated package batch. If an older
    /// writer panicked, the replacement payload is complete, so overwriting the
    /// inaccessible value and clearing the poison is safe.
    pub fn replace_package_info(
        &self,
        packages: Vec<PackageInfo>,
        failures: Vec<al_symbols::PackageLoadFailure>,
    ) {
        self.publish_package_inventory(packages, failures, PackageDiagnostics::default());
    }

    /// Only subscriber diagnostics can consult declarations from older packages.
    pub fn older_publisher_symbols(&self) -> Option<Arc<SymbolIndex>> {
        self.package_diagnostics.read().ok()?.older.clone()
    }

    fn publish_package_inventory(
        &self,
        packages: Vec<PackageInfo>,
        failures: Vec<al_symbols::PackageLoadFailure>,
        diagnostics: PackageDiagnostics,
    ) {
        *self
            .package_diagnostics
            .write()
            .unwrap_or_else(|err| err.into_inner()) = diagnostics;
        *self
            .package_load_failures
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = failures;
        match self.package_info.write() {
            Ok(mut guard) => *guard = packages,
            Err(poisoned) => {
                *poisoned.into_inner() = packages;
                self.package_info.clear_poison();
                tracing::warn!(
                    "discarded poisoned package inventory during complete generation replacement"
                );
            }
        }
    }

    /// Get or lazily build the cached insight graph.
    pub fn get_or_build_insight_graph(&self) -> Result<Arc<InsightGraph>, WorkspaceStateError> {
        {
            let revision = self.insight_revision();
            let guard = self
                .insight_graph
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?;
            if let Some(arc) = guard.as_ref() {
                if self.cached_revision_matches(
                    &self.insight_graph_revision,
                    "insight_graph_revision",
                    revision,
                )? {
                    return Ok(Arc::clone(arc));
                }
            }
        }
        let mut guard = self
            .insight_graph
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?;
        // Invalidation takes this same write lock, so the revision read here
        // still describes the graph built below.
        let revision = self.insight_revision();
        if let Some(arc) = guard.as_ref() {
            if self.cached_revision_matches(
                &self.insight_graph_revision,
                "insight_graph_revision",
                revision,
            )? {
                return Ok(Arc::clone(arc));
            }
        }
        let build = || {
            let mut g = InsightGraph::new();
            g.build_from_index(&self.symbols);
            g
        };
        let graph = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(build)
            }
            _ => build(),
        };
        let arc = Arc::new(graph);
        *guard = Some(Arc::clone(&arc));
        *self
            .insight_graph_revision
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph_revision"))? = Some(revision);
        Ok(arc)
    }

    /// Invalidate both graph caches.
    pub fn invalidate_insight_graph(&self) {
        self.insight_invalidation_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.call_invalidation_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.call_graph_reuse.note_unknown_edit();
        self.call_graph_reuse.forget();
        reset_optional_cache(&self.insight_graph, "insight_graph");
        reset_optional_cache(&self.insight_graph_revision, "insight_graph_revision");
        reset_optional_cache(&self.call_graph, "call_graph");
        reset_optional_cache(&self.call_graph_revision, "call_graph_revision");
        reset_optional_cache(
            &self.call_graph_dependency_fingerprint,
            "call_graph_dependency_fingerprint",
        );
    }

    /// [`Self::invalidate_insight_graph`] after an edit of `path` whose parse
    /// declares other objects or procedures than before. The kept build
    /// stays, and the next build compares the declarations of `path` with
    /// it: the edits typed between two pauses often pass through states that
    /// lose declarations (an open string, `var` typed above a declaration)
    /// and end with the declarations they started with, and then the build
    /// reuses the kept one. When they differ, the build is a full one.
    pub fn invalidate_insight_graph_for_edit(&self, path: &std::path::Path) {
        // Noted before the revisions move, as in
        // `invalidate_call_graph_for_edit`.
        self.call_graph_reuse.note_edit(path);
        let before = self
            .insight_invalidation_revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        // A kept build that was current before this edit stays current: the
        // edited path is checked against it.
        self.call_graph_reuse
            .advance_kept_revision(before, before + 1);
        self.call_invalidation_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        reset_optional_cache(&self.insight_graph, "insight_graph");
        reset_optional_cache(&self.insight_graph_revision, "insight_graph_revision");
        reset_optional_cache(&self.call_graph, "call_graph");
        reset_optional_cache(&self.call_graph_revision, "call_graph_revision");
        reset_optional_cache(
            &self.call_graph_dependency_fingerprint,
            "call_graph_dependency_fingerprint",
        );
    }

    /// Invalidate the call graph while retaining the insight graph. The next
    /// build is a full one.
    pub fn invalidate_call_graph_only(&self) {
        self.call_graph_reuse.note_unknown_edit();
        self.invalidate_call_graph_revision();
    }

    /// Invalidate the call graph after an edit of `path` that changed no
    /// object or procedure declaration. The next build reuses the last full
    /// one when the declarations of `path` still match it.
    pub fn invalidate_call_graph_for_edit(&self, path: &std::path::Path) {
        // Noted before the revision moves, so a build that sees the new
        // revision also sees the path.
        self.call_graph_reuse.note_edit(path);
        self.invalidate_call_graph_revision();
    }

    fn invalidate_call_graph_revision(&self) {
        self.call_invalidation_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        reset_optional_cache(&self.call_graph, "call_graph");
        reset_optional_cache(&self.call_graph_revision, "call_graph_revision");
        reset_optional_cache(
            &self.call_graph_dependency_fingerprint,
            "call_graph_dependency_fingerprint",
        );
    }

    #[inline]
    fn insight_revision(&self) -> u64 {
        self.insight_invalidation_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    fn call_graph_revision_now(&self) -> u64 {
        self.call_invalidation_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn cached_revision_matches(
        &self,
        lock: &std::sync::RwLock<Option<u64>>,
        component: &'static str,
        current: u64,
    ) -> Result<bool, WorkspaceStateError> {
        Ok(lock
            .read()
            .map_err(|_| WorkspaceStateError::poisoned(component))?
            .as_ref()
            == Some(&current))
    }

    /// Return a coherent summary of every AL object body embedded in the
    /// currently loaded Microsoft/third-party packages.
    ///
    /// Package source is immutable during normal editing, so it is cached
    /// separately from the workspace graph. A stable path/size/mtime
    /// fingerprint forces a rebuild when a package is downloaded or replaced.
    pub fn get_or_build_dependency_source_index(
        &self,
    ) -> Result<Arc<DependencySources>, DependencySourceError> {
        self.get_or_build_dependency_source_generation()
            .map(|(_, index)| index)
    }

    /// Whether the dependency source index of the loaded packages is built.
    ///
    /// This does not build it and does not wait for a build in progress, so
    /// a caller can leave out the rules that need the index until it is
    /// ready.
    pub fn dependency_source_index_is_ready(&self) -> bool {
        let (fingerprint, _) = self.dependency_package_fingerprint_reporting();
        match self.dependency_source_index.try_read() {
            Ok(cache) => cache
                .as_ref()
                .is_some_and(|cache| cache.fingerprint == fingerprint),
            Err(_) => false,
        }
    }

    /// Claim the background build of the dependency source index. Returns
    /// false while another caller holds the claim. The holder calls
    /// [`release_dependency_source_build`](Self::release_dependency_source_build)
    /// when its build ends.
    pub fn claim_dependency_source_build(&self) -> bool {
        !self
            .dependency_source_build_claimed
            .swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    /// End a claim taken with
    /// [`claim_dependency_source_build`](Self::claim_dependency_source_build).
    pub fn release_dependency_source_build(&self) {
        self.dependency_source_build_claimed
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// The result of the whole-project pass named `key`, computed by
    /// `compute` once per workspace generation, call graph invalidation and
    /// dependency package set.
    ///
    /// Concurrent callers wait for the first one and share its result. A
    /// result computed while the generation moved is returned but not kept.
    /// `compute` must read only the workspace sources, symbols and dependency
    /// packages, and must not call this method itself.
    pub fn cached_project_pass<T, E>(
        &self,
        key: &'static str,
        compute: impl FnOnce() -> Result<T, E>,
    ) -> Result<Arc<T>, E>
    where
        T: std::any::Any + Send + Sync,
    {
        self.project_pass_cache.get_or_compute(
            key,
            || {
                (
                    (self.generation_revision(), self.call_graph_revision_now()),
                    self.dependency_package_fingerprint_reporting().0,
                )
            },
            compute,
        )
    }

    /// The inputs [`cached_project_pass`](Self::cached_project_pass) keys a
    /// result on, for a caller that keeps its own cache of a pass that reads
    /// the symbols or the call graph.
    pub fn project_pass_stamp(&self) -> ProjectPassStamp {
        ProjectPassStamp {
            generation: self.generation_revision(),
            call_graph: self.call_graph_revision_now(),
            packages: self.dependency_package_fingerprint_reporting().0,
        }
    }

    /// How many embedded `.al` files the current dependency-source generation
    /// had to skip (unparseable or declaration-free).
    ///
    /// Building the index degrades per file, so a non-zero count means
    /// dependency-backed navigation and call-graph edges are incomplete.
    /// Returns `None` when no generation has been built yet.
    pub fn dependency_source_skipped_files(&self) -> Result<Option<usize>, DependencySourceError> {
        let cache = self
            .dependency_source_index
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("dependency_source_index"))?;
        Ok(cache.as_ref().map(|cache| cache.skipped_files))
    }

    /// Why the current generation left packages out, one message per package.
    pub fn dependency_source_skipped_packages(&self) -> Result<Vec<String>, DependencySourceError> {
        let cache = self
            .dependency_source_index
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("dependency_source_index"))?;
        Ok(cache
            .as_ref()
            .map(|cache| cache.skipped_packages.clone())
            .unwrap_or_default())
    }

    fn get_or_build_dependency_source_generation(
        &self,
    ) -> Result<(DependencyFingerprint, Arc<DependencySources>), DependencySourceError> {
        let (fingerprint, mut skipped_packages) = self.dependency_package_fingerprint_reporting();
        {
            let cache = self
                .dependency_source_index
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("dependency_source_index"))?;
            if let Some(cache) = cache
                .as_ref()
                .filter(|cache| cache.fingerprint == fingerprint)
            {
                return Ok((fingerprint, Arc::clone(&cache.index)));
            }
        }

        // Summarising every package reads and parses each `.app`, so run it under
        // block_in_place like the call graph build below (neon-12).
        let build = || -> Result<_, DependencySourceError> {
            let mut cache = self
                .dependency_source_index
                .write()
                .map_err(|_| WorkspaceStateError::poisoned("dependency_source_index"))?;
            if let Some(existing) = cache
                .as_ref()
                .filter(|existing| existing.fingerprint == fingerprint)
            {
                return Ok((fingerprint, Arc::clone(&existing.index)));
            }

            let mut packages = Vec::with_capacity(fingerprint.len());
            let mut skipped_files = 0usize;
            let mut files_done = 0usize;
            let mut from_disk = 0usize;
            let mut entries = std::collections::HashSet::new();
            // Decided once: a generation that finds the directory open to other
            // users reads nothing from it, even after its own writes close it.
            let disk_readable = self
                .source_summary_cache
                .get()
                .is_some_and(SourceSummaryCache::is_readable);
            self.dependency_source_progress.begin(fingerprint.len());
            for (app_path, _, _) in &fingerprint {
                self.dependency_source_progress.finished_package(files_done);
                // Degrade per package the way the build degrades per file: one
                // `.app` whose embedded source trips a limit, or that was
                // rewritten mid-build, must not take call-graph and insight
                // features down for every other package.
                match self.package_source_summary(app_path, disk_readable) {
                    Ok(loaded) => {
                        skipped_files += loaded.summary.skipped_files;
                        files_done += loaded.summary.files.len();
                        if loaded.from_disk {
                            from_disk += 1;
                            self.dependency_source_progress.loaded_package_from_disk();
                        }
                        entries.extend(loaded.entry);
                        packages.push((app_path.clone(), loaded.summary));
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "dependency source index: skipping a package whose source cannot be summarized"
                        );
                        skipped_packages.push(error.to_string());
                    }
                }
            }
            if let Some(disk) = self.source_summary_cache.get() {
                disk.retain(&entries);
            }
            let index = Arc::new(DependencySources::new(packages));
            self.dependency_source_progress.finish(index.len());
            tracing::info!(
                packages = fingerprint.len(),
                packages_from_disk = from_disk,
                source_files = index.len(),
                skipped_files,
                skipped_packages = skipped_packages.len(),
                "dependency AL source index ready"
            );
            *cache = Some(DependencySourceCache {
                fingerprint: fingerprint.clone(),
                index: Arc::clone(&index),
                skipped_files,
                skipped_packages,
            });
            Ok((fingerprint, index))
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(build)
            }
            _ => build(),
        }
    }

    /// Keep package summaries in `cache` between starts. Returns `false` when
    /// a cache was already set, which stays in use.
    pub fn enable_source_summary_cache(&self, cache: SourceSummaryCache) -> bool {
        self.source_summary_cache.set(cache).is_ok()
    }

    /// The summarized source of one package: its entry in the summary cache
    /// when `disk_readable` and one matches, otherwise summarized from the
    /// `.app` and written back.
    fn package_source_summary(
        &self,
        app_path: &Path,
        disk_readable: bool,
    ) -> Result<LoadedPackageSummary, DependencySourceError> {
        self.cached_package_summary(app_path, disk_readable, || {
            PackageSourceSummary::build(app_path, || self.dependency_source_progress.indexed_file())
                .map(Arc::new)
        })
    }

    /// [`Self::package_source_summary`] with `build` summarizing the package.
    fn cached_package_summary(
        &self,
        app_path: &Path,
        disk_readable: bool,
        build: impl Fn() -> Result<Arc<PackageSourceSummary>, DependencySourceError>,
    ) -> Result<LoadedPackageSummary, DependencySourceError> {
        let Some(disk) = self.source_summary_cache.get() else {
            return build().map(LoadedPackageSummary::built);
        };
        let key = match PackageKey::of(app_path) {
            Ok(key) => key,
            Err(error) => {
                tracing::debug!(
                    package = %app_path.display(),
                    %error,
                    "source summary cache: cannot hash the package; building without the cache"
                );
                return build().map(LoadedPackageSummary::built);
            }
        };
        let entry = disk.entry_name(&key);
        if let Some(summary) = disk_readable.then(|| disk.load(&key)).flatten() {
            self.dependency_source_progress
                .indexed_files(summary.files.len());
            return Ok(LoadedPackageSummary {
                summary: Arc::new(summary),
                from_disk: true,
                entry: Some(entry),
            });
        }
        let summary = build()?;
        // A package without embedded source costs nothing to summarize again,
        // and an entry for it would only take disk space.
        if summary.files.is_empty() {
            return Ok(LoadedPackageSummary::built(summary));
        }
        // The key was taken before the build read the package. A package
        // replaced in between (a symbol download, a dependency build) would
        // pair the old bytes' key with the new bytes' summary, so the key is
        // taken again and the entry saved only when the two agree.
        match PackageKey::of(app_path) {
            Ok(after) if after == key => {}
            Ok(_) => {
                tracing::debug!(
                    package = %app_path.display(),
                    "source summary cache: the package changed while it was summarized. Not saving"
                );
                return Ok(LoadedPackageSummary::built(summary));
            }
            Err(error) => {
                tracing::debug!(
                    package = %app_path.display(),
                    %error,
                    "source summary cache: cannot hash the package again. Not saving"
                );
                return Ok(LoadedPackageSummary::built(summary));
            }
        }
        if let Err(error) = disk.save(&key, &summary) {
            tracing::warn!(
                package = %app_path.display(),
                dir = %disk.dir().display(),
                %error,
                "source summary cache: could not write the entry"
            );
        }
        Ok(LoadedPackageSummary {
            summary,
            from_disk: false,
            entry: Some(entry),
        })
    }

    /// How far the dependency AL source index has got.
    ///
    /// Readable while the build holds the index write lock, which is the only
    /// time the answer matters.
    pub fn dependency_source_progress(&self) -> DependencySourceProgressSnapshot {
        self.dependency_source_progress.snapshot()
    }

    /// Whether the call graph is being built, and how long it has taken.
    /// Readable while the build runs.
    pub fn call_graph_progress(&self) -> CallGraphProgressSnapshot {
        self.call_graph_progress.snapshot()
    }

    /// Whether the cached call graph matches the current workspace files and
    /// packages. Builds nothing and does not wait for a build in progress.
    ///
    /// Workspace objects' fields and methods enter the symbol index with the
    /// graph, so a lookup that must answer at once asks this before it uses
    /// them.
    pub fn call_graph_is_current(&self) -> bool {
        let (dependency_fingerprint, _) = self.dependency_package_fingerprint_reporting();
        let revision = self.call_graph_revision_now();
        let revision_matches = matches!(
            self.call_graph_revision.try_read(),
            Ok(built_at) if *built_at == Some(revision)
        );
        let built = matches!(self.call_graph.try_read(), Ok(graph) if graph.is_some());
        let packages_match = matches!(
            self.call_graph_dependency_fingerprint.try_read(),
            Ok(built_from) if built_from.as_ref() == Some(&dependency_fingerprint)
        );
        revision_matches && built && packages_match
    }

    /// How many times the call graph has been built since this workspace was
    /// created. Callers that join an in-flight build do not add to it.
    pub fn call_graph_build_count(&self) -> u64 {
        self.call_graph_builds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The fingerprint plus one message per loaded package that could not be
    /// inspected.
    ///
    /// A package deleted or renamed since it was loaded is left out rather
    /// than failing the whole workspace: the shorter fingerprint already
    /// forces the rebuild that drops it, and the message travels with the
    /// generation so the omission is visible.
    fn dependency_package_fingerprint_reporting(&self) -> (DependencyFingerprint, Vec<String>) {
        let mut fingerprint = Vec::new();
        let mut missing = Vec::new();
        for path in self.symbols.loaded_package_paths() {
            let stamp = std::fs::metadata(&path).and_then(|metadata| {
                let modified = metadata.modified()?;
                Ok((metadata.len(), modified))
            });
            match stamp {
                Ok((len, modified)) => fingerprint.push((path, len, modified)),
                Err(source) => {
                    tracing::warn!(
                        package = %path.display(),
                        %source,
                        "skipping a loaded package that can no longer be inspected"
                    );
                    missing.push(
                        DependencySourceError::InspectPackage {
                            path: path.clone(),
                            source,
                        }
                        .to_string(),
                    );
                }
            }
        }
        fingerprint.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        fingerprint.dedup_by(|left, right| left.0 == right.0);
        (fingerprint, missing)
    }

    /// Resolve the outgoing call edges of every workspace procedure in the
    /// cached call graph.
    ///
    /// The build resolves only high-fanout files eagerly; the rest resolve
    /// when a query reaches them. A query that reads *incoming* edges
    /// (`entrypoints`: who calls this?) or walks a subscriber's body (`trace`)
    /// never reaches them, so a procedure called only from a low-fanout file
    /// looked uncalled. Holding `call_graph_build_lock` keeps a rebuild from
    /// publishing a new graph while this fills in the current one; the lock
    /// order (build lock, then graph locks) is the builder's own.
    /// A graph this call completed returns at once: every invalidation
    /// replaces the cached graph, and a new graph starts incomplete.
    pub fn complete_workspace_call_edges(&self) -> Result<(), CallGraphBuildError> {
        drop(self.get_or_build_call_graph()?);
        let _build_lock = self
            .call_graph_build_lock
            .lock()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph_build_lock"))?;
        let Some(insight) = self
            .insight_graph
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?
            .as_ref()
            .cloned()
        else {
            return Ok(());
        };
        let mut guard = self
            .call_graph
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?;
        let Some(call_graph) = guard.as_mut() else {
            return Ok(());
        };
        if call_graph.workspace_edges_complete() {
            return Ok(());
        }
        let mut resolve = || {
            let rows = self.workspace_call_rows(&insight)?;
            al_insight::calls::resolve_all_call_edges_from_rows(
                rows.iter().flat_map(|file| file.iter()),
                call_graph,
            )
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(resolve)
            }
            _ => resolve(),
        }?;
        call_graph.mark_workspace_edges_complete();
        Ok(())
    }

    /// Get (or lazily build) the cached CallGraph.
    ///
    /// **Lock ordering invariant:** This function briefly validates
    /// `dependency_source_index` before reading graph caches. On the slow path
    /// it then takes `call_graph_build_lock`, revalidates dependency source, and
    /// publishes `insight_graph` → `call_graph` → its dependency fingerprint.
    /// No dependency or graph data guard is held while acquiring the build
    /// mutex. Any new code that touches these locks MUST preserve that ordering
    /// or the daemon can deadlock.
    pub fn get_or_build_call_graph(
        &self,
    ) -> Result<
        (
            Arc<InsightGraph>,
            std::sync::RwLockReadGuard<'_, Option<CallGraph>>,
        ),
        CallGraphBuildError,
    > {
        let (dependency_fingerprint, _) = self.get_or_build_dependency_source_generation()?;
        {
            let revision = self.call_graph_revision_now();
            let insight = self
                .insight_graph
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?
                .as_ref()
                .cloned();
            let cg_guard = self
                .call_graph
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?;
            let fingerprint_guard = self
                .call_graph_dependency_fingerprint
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("call_graph_dependency_fingerprint"))?;
            let current = self.cached_revision_matches(
                &self.call_graph_revision,
                "call_graph_revision",
                revision,
            )?;
            if let Some(insight) = insight.filter(|_| {
                current
                    && cg_guard.is_some()
                    && fingerprint_guard.as_ref() == Some(&dependency_fingerprint)
            }) {
                drop(fingerprint_guard);
                return Ok((insight, cg_guard));
            }
        }

        let _build_lock = self
            .call_graph_build_lock
            .lock()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph_build_lock"))?;
        let (dependency_fingerprint, dependency_sources) =
            self.get_or_build_dependency_source_generation()?;
        {
            let revision = self.call_graph_revision_now();
            let insight = self
                .insight_graph
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?
                .as_ref()
                .cloned();
            let cg_guard = self
                .call_graph
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?;
            let fingerprint_guard = self
                .call_graph_dependency_fingerprint
                .read()
                .map_err(|_| WorkspaceStateError::poisoned("call_graph_dependency_fingerprint"))?;
            let current = self.cached_revision_matches(
                &self.call_graph_revision,
                "call_graph_revision",
                revision,
            )?;
            if let Some(insight) = insight.filter(|_| {
                current
                    && cg_guard.is_some()
                    && fingerprint_guard.as_ref() == Some(&dependency_fingerprint)
            }) {
                drop(fingerprint_guard);
                return Ok((insight, cg_guard));
            }
        }

        // Read before the build so an invalidation that lands while the build
        // runs leaves the published graphs tagged with the older revision, and
        // the next query rebuilds instead of reusing them.
        let built_at_insight_revision = self.insight_revision();
        let built_at_call_revision = self.call_graph_revision_now();
        // Counted so single-flight can be asserted: concurrent callers block
        // on `call_graph_build_lock` above, find the published graph in the
        // re-check, and never reach here.
        self.call_graph_builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let build_mark = self.call_graph_progress.begin();
        let dependency_files = dependency_sources.files();
        let build = || {
            // After edits inside procedure bodies only the call edges change:
            // keep the insight graph and node table of the last full build,
            // resolve the workspace edges again and replay the recorded
            // dependency summary edges.
            if let Some(built) = self.reuse_call_graph(
                built_at_insight_revision,
                &dependency_fingerprint,
                &dependency_files,
            ) {
                return Ok((built, None));
            }
            let (built, record) = self.full_call_graph_build(&dependency_files)?;
            Ok::<_, CallGraphBuildError>((built, Some(record)))
        };
        let ((insight, cg), record) = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(build)
            }
            _ => build(),
        }?;
        if let Some(record) = record {
            self.keep_call_graph_build(
                &insight,
                built_at_insight_revision,
                dependency_fingerprint.clone(),
                record,
            );
        }

        // Acquire every publication lock before mutating any of them. If one
        // lock is poisoned, no partial graph generation is published.
        let mut ig_guard = self
            .insight_graph
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?;
        let mut cg_guard = self
            .call_graph
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?;
        let mut fingerprint_guard = self
            .call_graph_dependency_fingerprint
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph_dependency_fingerprint"))?;
        let mut ig_revision_guard = self
            .insight_graph_revision
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph_revision"))?;
        let mut cg_revision_guard = self
            .call_graph_revision
            .write()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph_revision"))?;
        *ig_guard = Some(Arc::clone(&insight));
        *cg_guard = Some(cg);
        *fingerprint_guard = Some(dependency_fingerprint);
        *ig_revision_guard = Some(built_at_insight_revision);
        *cg_revision_guard = Some(built_at_call_revision);
        drop(cg_revision_guard);
        drop(ig_revision_guard);
        drop(fingerprint_guard);
        drop(cg_guard);
        drop(ig_guard);
        build_mark.succeeded();

        let guard = self
            .call_graph
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?;
        Ok((insight, guard))
    }

    pub fn memory_stats(&self) -> Result<WorkspaceMemoryStats, WorkspaceStateError> {
        let symbol_count = self.symbols.len();
        let open_docs = self.documents.len();
        let workspace_files = self.file_index.files.len();
        let procedure_index_entries = self.file_index.procedures.len();
        let error_code_count = self.error_codes.len();
        let builtin_count = self
            .builtins
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("builtins"))?
            .len();
        let packages = self
            .package_info
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("package_info"))?;
        let package_count = packages.len();
        let symbol_index_memory = self.symbols.memory_stats();
        let document_store_memory = self.documents.memory_stats();
        let file_index_memory = self.file_index.memory_stats();
        let package_metadata_bytes = packages
            .iter()
            .map(|package| {
                std::mem::size_of::<PackageInfo>()
                    + package.name.capacity()
                    + package.publisher.capacity()
                    + package.version.capacity()
            })
            .sum();
        drop(packages);
        let dependency_source = self
            .dependency_source_index
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("dependency_source_index"))?
            .as_ref()
            .map(|cache| (cache.index.memory_stats(), cache.index.len()));
        let (dependency_source_index_memory, dependency_source_files) = match dependency_source {
            Some((stats, files)) => (Some(stats), files),
            None => (None, 0),
        };
        let insight_graph_memory = self
            .insight_graph
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("insight_graph"))?
            .as_ref()
            .map(|graph| graph.memory_stats());
        let call_graph_memory = self
            .call_graph
            .read()
            .map_err(|_| WorkspaceStateError::poisoned("call_graph"))?
            .as_ref()
            .map(|graph| graph.memory_stats());

        Ok(WorkspaceMemoryStats {
            symbol_count,
            open_docs,
            workspace_files,
            procedure_index_entries,
            error_code_count,
            builtin_count,
            package_count,
            symbol_index_memory,
            document_store_memory,
            file_index_memory,
            package_metadata_bytes,
            dependency_source_index_memory,
            dependency_source_files,
            insight_graph_memory,
            call_graph_memory,
        })
    }
}

/// Reset an optional cache without reading the protected value.
///
/// This is a deliberate recovery boundary: unlike query paths, invalidation
/// can safely repair a poisoned cache because `None` replaces the whole value.
fn reset_optional_cache<T>(lock: &std::sync::RwLock<Option<T>>, component: &'static str) {
    match lock.write() {
        Ok(mut guard) => *guard = None,
        Err(poisoned) => {
            *poisoned.into_inner() = None;
            lock.clear_poison();
            tracing::warn!(component, "discarded and repaired poisoned workspace cache");
        }
    }
}

/// Approximate memory statistics for diagnostic/observability.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMemoryStats {
    pub symbol_count: usize,
    pub open_docs: usize,
    pub workspace_files: usize,
    pub procedure_index_entries: usize,
    pub error_code_count: usize,
    pub builtin_count: usize,
    pub package_count: usize,
    pub symbol_index_memory: al_symbols::SymbolIndexMemoryStats,
    pub document_store_memory: al_source::documents::DocumentStoreMemoryStats,
    pub file_index_memory: al_source::file_index::FileIndexMemoryStats,
    pub package_metadata_bytes: usize,
    /// The summarized AL source of every loaded package, when that index is
    /// built.
    pub dependency_source_index_memory: Option<DependencySourceMemoryStats>,
    pub dependency_source_files: usize,
    pub insight_graph_memory: Option<al_insight::graph::InsightGraphMemoryStats>,
    pub call_graph_memory: Option<al_insight::index::CallGraphMemoryStats>,
}

/// Result of a successful core workspace initialization.
///
/// Callers (LSP and daemon) consume this to perform their transport-specific
/// post-init steps (sending notifications, opening files in DocumentStore, etc.).
#[derive(Debug)]
pub struct CoreInitResult {
    pub file_count: usize,
    pub package_count: usize,
    pub total_symbols: usize,
    pub has_toolchain: bool,
    /// Configured symbol packages that could not be loaded (corrupt/truncated
    /// `.app` files). Initialization proceeds without them; callers can
    /// surface these as diagnostics/notifications.
    pub package_load_failures: Vec<al_symbols::PackageLoadFailure>,
}

#[derive(Debug, thiserror::Error)]
pub enum CoreInitError {
    #[error(transparent)]
    Project(#[from] al_project::errors::DiscoveryError),
    #[error(transparent)]
    SourceScan(#[from] al_source::file_index::ScanError),
    #[error(transparent)]
    State(#[from] WorkspaceStateError),
}

#[derive(Default)]
struct PackageDiagnostics {
    paths: Option<Vec<PathBuf>>,
    older: Option<Arc<SymbolIndex>>,
}

struct WorkspacePackages {
    info: Vec<PackageInfo>,
    failures: Vec<al_symbols::PackageLoadFailure>,
    diagnostics: PackageDiagnostics,
}

fn load_workspace_packages(
    project: &mut AlProject,
    config: &AlConfig,
    symbols: &SymbolIndex,
) -> Result<WorkspacePackages, al_project::errors::DiscoveryError> {
    let inventory = project.apply_symbol_settings_with_inventory(config)?;
    let cache = al_symbols::cache::SymbolCache::default_location();
    let mut info = Vec::new();
    let mut older = None;
    let (_, failures) = symbols.load_package_inventory(
        &inventory.paths,
        &cache,
        &inventory.incompatible,
        |package, objects| {
            info.push(PackageInfo::from(package));
            if !objects.is_empty() {
                older
                    .get_or_insert_with(|| Arc::new(SymbolIndex::new()))
                    .add_entries_owned(objects);
            }
        },
    );
    Ok(WorkspacePackages {
        info,
        failures,
        diagnostics: PackageDiagnostics {
            paths: (inventory.paths != project.packages).then_some(inventory.paths),
            older,
        },
    })
}

/// Initialize the common parts of a workspace.
///
/// Shared by the LSP and daemon initialization paths. Discovers the project and
/// toolchain, loads symbols, and indexes workspace files. The caller remains
/// responsible for transport-specific notifications and document setup.
///
/// A directory without `app.json` is a valid syntax-only workspace. Invalid
/// project metadata or an incomplete source scan is not: those states return a
/// concrete error instead of publishing an apparently complete partial index.
pub async fn initialize_core_workspace(
    workspace: &Workspace,
    project_root: &std::path::Path,
) -> Result<CoreInitResult, CoreInitError> {
    let file_count;
    let mut package_count = 0usize;
    let mut total_symbols = 0usize;
    let mut package_load_failures = Vec::new();

    // Bridge sync filesystem walks (find_project + file_index.scan) onto the
    // Tokio blocking pool so they don't stall the worker for the hundreds of
    // stat()/read_dir() calls a real BC workspace performs. block_in_place
    // is used because we hold a `&Workspace` borrow that cannot be moved into
    // spawn_blocking. The al-lsp runtime is multi-threaded.
    let project_result =
        tokio::task::block_in_place(|| al_project::project::find_project(project_root));
    match project_result {
        Ok(mut project) => {
            let config = workspace.config.read().await.clone();
            // Taken before the folders are listed, so a package copied in
            // while they load moves the stamp and the first refresh loads it.
            let packages_stamp =
                al_project::project::package_folders_fingerprint(&project.root, &config);
            let WorkspacePackages {
                info: loaded,
                failures,
                diagnostics,
            } = load_workspace_packages(&mut project, &config, &workspace.symbols)?;
            // The manifest name and the root are repository text, and this line
            // reaches a terminal and the editor's log panel.
            tracing::info!(
                name = %al_project::trust::escape_controls(&project.app_json.name),
                root = %al_project::trust::escape_controls(&project.root.display().to_string()),
                packages = project.packages.len(),
                "workspace: project discovered"
            );

            for failure in &failures {
                tracing::warn!(
                    path = %failure.path.display(),
                    message = %failure.message,
                    "workspace: skipping unreadable symbol package"
                );
            }
            package_load_failures.clone_from(&failures);
            total_symbols = loaded.iter().map(|p| p.object_count).sum();
            package_count = loaded.len();
            tracing::info!(
                packages = package_count,
                symbols = total_symbols,
                failed_packages = package_load_failures.len(),
                "workspace: loaded symbol packages"
            );
            // Load runtime enum definitions (compiler built-ins not in any package).
            workspace.symbols.load_runtime_enums();

            workspace.invalidate_insight_graph();

            workspace.publish_package_inventory(loaded, failures, diagnostics);

            // Scan workspace .al files. The helper runs the synchronous walk
            // in block_in_place because this still holds the &Workspace borrow.
            file_count = scan_workspace_files(&workspace.file_index, &project.root)?;

            *workspace.project.write().await = Some(project);
            workspace.project_file_stamps.lock().await.packages = Some(packages_stamp);

            tracing::info!(
                symbols = workspace.symbols.len(),
                workspace_files = file_count,
                workspace_objects = workspace.file_index.object_count(),
                "workspace: initialized"
            );
        }
        Err(al_project::errors::DiscoveryError::NoProjectFound { .. }) => {
            tracing::info!(root = %project_root.display(), "workspace: no app.json; using syntax-only workspace");

            // Still scan for .al files even without a project.
            file_count = scan_workspace_files(&workspace.file_index, project_root)?;
        }
        Err(e) => {
            tracing::warn!(error = %e, root = %project_root.display(), "workspace: project discovery failed");
            return Err(CoreInitError::Project(e));
        }
    }

    let has_toolchain = match al_project::toolchain::find_toolchain_for(Some(project_root)) {
        Ok(tc) => {
            tracing::info!(version = %tc.version, "workspace: toolchain found");
            set_toolchain(workspace, tc).await;
            true
        }
        Err(e) => {
            tracing::info!(error = %e, "workspace: no toolchain (syntax-only mode)");
            false
        }
    };

    Ok(CoreInitResult {
        file_count,
        package_count,
        total_symbols,
        has_toolchain,
        package_load_failures,
    })
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

/// The `(kind, id, name)` of every object `path` declares, in document order,
/// lowercased. A file can declare several objects; comparing only the first
/// missed an edit that renamed or renumbered a later one.
fn file_object_identities(
    workspace: &Workspace,
    path: &std::path::Path,
) -> Vec<(String, Option<i64>, String)> {
    workspace
        .file_index
        .object_infos_in(path)
        .iter()
        .map(|info| {
            (
                info.kind.to_ascii_lowercase(),
                info.id,
                info.name.identifier_key(),
            )
        })
        .collect()
}

/// The manifest `preprocessorSymbols` of the package a virtual source file
/// belongs to. Virtual files sit in `virtual_file::cache_dir()/<package>/`,
/// where no `app.json` exists, so the file index finds no symbols for them.
/// Same-named packages share a folder: the symbols are used only when every
/// such package lists the same ones. `None` for any other path.
fn virtual_file_symbols(workspace: &Workspace, path: &Path) -> Option<Arc<[String]>> {
    let package_dir = path.parent()?;
    if package_dir.parent()? != al_symbols::virtual_file::cache_dir() {
        return None;
    }
    let dir_name = package_dir.file_name()?.to_str()?;
    let mut found: Option<Arc<[String]>> = None;
    for app_path in workspace.symbols.app_paths_in_package_dir(dir_name) {
        let symbols = al_symbols::source_index::get_or_build(&app_path)
            .ok()?
            .preprocessor_symbols();
        match &found {
            Some(previous) if *previous != symbols => return None,
            _ => found = Some(symbols),
        }
    }
    found
}

/// The last parse of an open buffer, captured while the caller holds the
/// generation write guard. Applying the edit clears the document's tree.
pub struct PreviousParse {
    text: Arc<String>,
    tree: tree_sitter::Tree,
    symbols: Arc<[String]>,
}

impl PreviousParse {
    pub fn capture(workspace: &Workspace, uri: &url::Url) -> Option<Self> {
        let (text, tree) = workspace.documents.get_cached_parse(uri)?;
        let symbols = workspace.documents.preprocessor_symbols(uri);
        Some(Self {
            text,
            tree,
            symbols,
        })
    }
}

/// Under the generation write guard, give the editor both parts of the
/// indexed parse. Call only after matching the open text or indexing its
/// overlay. The tree alone cannot tell a reparse which symbols were active.
pub fn reuse_indexed_parse(
    workspace: &Workspace,
    index: &FileIndex,
    uri: &url::Url,
    path: &Path,
) -> bool {
    let (Some(entry), Some(version)) = (
        index.cached_parse_entry(path),
        workspace.documents.get_version(uri),
    ) else {
        return false;
    };
    workspace
        .documents
        .set_preprocessor_symbols(uri, index.preprocessor_symbols_for(path));
    workspace
        .documents
        .cache_tree(uri, version, entry.1.clone());
    true
}

/// Update workspace index and document cache when a file is opened or changed.
///
/// Parses the text exactly once, warms the document cache with the resulting
/// tree, then updates the file index via [`FileIndex::add_file_with_tree`] —
/// avoiding the double-parse that occurred when `al-lsp` called `parse_quick`
/// followed by `file_index.add_file` (which also called `parse_quick` internally).
///
/// If `uri` is not a `file://` URI, the full composed symbol cache is invalidated
/// as a safe fallback.
pub fn on_document_change(workspace: &Workspace, uri: &url::Url, text: &str) {
    on_document_edit(workspace, uri, text, None);
}

/// Reuse the parser's exact replacement before releasing the old buffer.
/// The previous snapshot is shared, never copied or stored in the index.
pub struct DocumentEdit {
    pub scope: al_syntax::parser::EditScope,
    pub replacement: Option<(Arc<String>, tree_sitter::InputEdit)>,
}

/// Publish an edit and report whether other files may need rebinding.
/// Use the parse captured before the document store changed.
/// Keep the generation write guard from capture through publication.
pub fn on_document_edit(
    workspace: &Workspace,
    uri: &url::Url,
    text: &str,
    previous: Option<PreviousParse>,
) -> DocumentEdit {
    use al_syntax::parser::EditScope;
    let symbols = uri
        .to_file_path()
        .map(|path| {
            virtual_file_symbols(workspace, &path)
                .unwrap_or_else(|| workspace.file_index.preprocessor_symbols_for(&path))
        })
        .unwrap_or_default();
    workspace
        .documents
        .set_preprocessor_symbols(uri, symbols.clone());
    // The external scanner does not store app.json symbols in the tree.
    let previous = previous.filter(|old| old.symbols == symbols);
    let (tree, mut edit) = match previous {
        Some(old) => {
            let (tree, scope, span) =
                al_syntax::AlParser::parse_editor_edit(text, &symbols, &old.text, old.tree);
            (
                tree,
                DocumentEdit {
                    scope,
                    replacement: Some((old.text, span)),
                },
            )
        }
        None => (
            al_syntax::AlParser::parse_editor_tree(text, &symbols, None),
            DocumentEdit {
                scope: EditScope::Declarations,
                replacement: None,
            },
        ),
    };

    let version = workspace.documents.get_version(uri).unwrap_or(0);
    workspace.documents.cache_tree(uri, version, tree.clone());

    // Capture procedure names before re-indexing to distinguish topology
    // changes from body-only edits.
    let topology_change = if let Ok(path) = uri.to_file_path() {
        if is_virtual_package_file(&path) {
            // A package source file stays out of the workspace file index, so
            // the workspace and its graphs are unchanged.
            workspace.mark_generation_changed();
            return edit;
        }
        let previous_identity = file_object_identities(workspace, &path);
        let prev_procs: std::collections::HashSet<String> = workspace
            .file_index
            .procedures_snapshot(&path)
            .into_iter()
            .collect();

        workspace
            .file_index
            .add_file_with_tree(path.clone(), text.to_string(), tree);

        let new_identity = file_object_identities(workspace, &path);
        for (_, _, name) in previous_identity.iter().chain(&new_identity) {
            workspace.symbols.invalidate_composed(name);
        }
        if previous_identity.is_empty() && new_identity.is_empty() {
            workspace.symbols.invalidate_all_composed();
        }
        // An extension's composed view is cached under its base object's name,
        // which the per-name calls above do not reach (neon-05).
        if previous_identity
            .iter()
            .chain(&new_identity)
            .any(|(kind, _, _)| kind.ends_with("extension"))
        {
            workspace.symbols.invalidate_all_composed();
        }

        // Compare new procedure set to the snapshot — same set ⇒ no topology
        // change ⇒ insight_graph stays valid.
        let new_procs: std::collections::HashSet<String> = workspace
            .file_index
            .procedures_snapshot(&path)
            .into_iter()
            .collect();
        prev_procs != new_procs || previous_identity != new_identity
    } else {
        workspace.symbols.invalidate_all_composed();
        // Non-file URI (virtual buffer etc.) — conservative: full invalidate.
        true
    };

    if topology_change {
        match uri.to_file_path() {
            Ok(path) => workspace.invalidate_insight_graph_for_edit(&path),
            Err(()) => workspace.invalidate_insight_graph(),
        }
    } else {
        // An edit that changed no object or procedure: the next call graph
        // build reuses the insight graph and node table of the last full
        // build and resolves the call edges again.
        match uri.to_file_path() {
            Ok(path) => workspace.invalidate_call_graph_for_edit(&path),
            Err(()) => workspace.invalidate_call_graph_only(),
        }
    }
    workspace.mark_generation_changed();
    if topology_change {
        edit.scope = EditScope::Declarations;
    }
    edit
}

/// Scan the `.al` files under `root`. The walk and the reads are synchronous,
/// so they run under `block_in_place`. Each file the scan set aside is logged.
fn scan_workspace_files(
    file_index: &FileIndex,
    root: &Path,
) -> Result<usize, al_source::file_index::ScanError> {
    let (count, skipped) = tokio::task::block_in_place(|| {
        file_index.scan_reporting_in(root, al_symbols::index_pool::index_pool().as_deref())
    })?;
    warn_skipped_files(&skipped);
    Ok(count)
}

/// Log each file a scan set aside. It stays out of the index until a later
/// scan reads it cleanly.
fn warn_skipped_files(skipped: &[IndexGap]) {
    for gap in skipped {
        tracing::warn!(
            path = %gap.path.display(),
            reason = %gap.message,
            "workspace: AL file skipped, not indexed"
        );
    }
}

/// Refresh for a daemon request, or return `None` if the published scan
/// started strictly after this request arrived. A scan already underway at
/// arrival may have passed an edited file. No time window is safe for it.
/// The caller holds the generation write lock until documents are in sync.
pub fn refresh_workspace_files_since(
    workspace: &Workspace,
    root: &Path,
    arrived: std::time::Instant,
) -> Result<Option<al_source::file_index::ScanDelta>, al_source::file_index::ScanError> {
    let mut last = workspace
        .last_scan
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.as_ref().is_some_and(|(started, path, revision)| {
        *started > arrived && path == root && *revision == workspace.generation_revision()
    }) {
        return Ok(None);
    }
    *last = None;
    let started = std::time::Instant::now();
    let delta = refresh_workspace_files(workspace, root)?;
    *last = Some((started, root.to_path_buf(), workspace.generation_revision()));
    Ok(Some(delta))
}

/// Bring the file index in line with the `.al` files under `root` on disk:
/// re-read the ones whose size or modification time changed, add new ones,
/// drop deleted ones, and invalidate what was derived from them.
///
/// For callers that hold no editor overlays. The daemon behind al-explorer and
/// MCP read the workspace once at startup and answered from that snapshot
/// until it exited, so a file an agent had just written or edited was
/// invisible to every query. An editor's open documents are newer than the
/// disk, so the LSP server must not use this for them.
pub fn refresh_workspace_files(
    workspace: &Workspace,
    root: &std::path::Path,
) -> Result<al_source::file_index::ScanDelta, al_source::file_index::ScanError> {
    let delta = workspace.file_index.incremental_scan(root)?;
    warn_skipped_files(&delta.skipped);
    if delta.is_empty() {
        return Ok(delta);
    }
    if delta.topology_changed {
        forget_vanished_workspace_objects(workspace);
    }
    // A table extension's edit changes the composed table under another
    // object's name, so the cache is dropped whole; it refills per object.
    workspace.symbols.invalidate_all_composed();
    if delta.topology_changed {
        workspace.invalidate_insight_graph();
    } else {
        // Disk refresh knows every changed path, just as didChange does.
        // Reuse checks each file's declarations against the last full build
        // and still resolves calls from the new text before routing a test.
        workspace
            .call_graph_reuse
            .note_edits(delta.changed.iter().map(|path| path.as_path()));
        workspace.invalidate_call_graph_revision();
    }
    workspace.mark_generation_changed();
    Ok(delta)
}

/// Read `app.json`, the debug configuration files and the symbol package
/// folders into the loaded project again when they changed since the last
/// call. A change in the folders also loads their packages into a new
/// symbol index.
///
/// For callers that hold no editor overlays, like [`refresh_workspace_files`].
/// The daemon loaded the project once at startup, so after `application` was
/// edited `download-symbols` kept asking for the old minimum versions until
/// the daemon exited, and a package copied into `.alpackages` was missing
/// from every answer. A manifest that no longer loads leaves the one read
/// before in place. Calls run one at a time, so every request after an edit
/// sees it.
pub async fn refresh_project_files(workspace: &Arc<Workspace>) {
    // The reload runs in its own task. A caller that is dropped, such as an
    // MCP request that is cancelled, leaves the reload to finish and publish.
    let owned = Arc::clone(workspace);
    let task = tokio::spawn(async move {
        let workspace: &Workspace = &owned;
        let Some(root) = loaded_project_root(workspace).await else {
            return;
        };
        let mut stamps = workspace.project_file_stamps.lock().await;
        let checking = std::time::Instant::now();
        refresh_manifest_and_launch_files(workspace, &root, &mut stamps).await;
        let manifest_us = checking.elapsed().as_micros() as u64;
        let packages = std::time::Instant::now();
        refresh_package_folders(workspace, &root, &mut stamps).await;
        tracing::debug!(
            manifest_us,
            packages_us = packages.elapsed().as_micros() as u64,
            "project inputs checked"
        );
    });
    if let Err(error) = task.await {
        tracing::warn!(%error, "workspace: the project file refresh task failed");
    }
}

/// Read `app.json` and the debug configuration files into the loaded project
/// again when they changed since the last call, by the rule
/// [`refresh_project_files`] applies to them.
///
/// For the language server. Its editor overlays are `.al` documents only: the
/// editor sends it no `app.json` or debug configuration file, so the disk
/// holds the newest copy of them. Only a change to direct dependencies
/// requires rebuilding the editor's package index under its publication lock.
pub async fn refresh_manifest_files(workspace: &Workspace) {
    let Some(root) = loaded_project_root(workspace).await else {
        return;
    };
    let mut stamps = workspace.project_file_stamps.lock().await;
    refresh_manifest_and_launch_files(workspace, &root, &mut stamps).await;
    if stamps.dependencies_changed {
        refresh_package_folders(workspace, &root, &mut stamps).await;
    }
}

/// For a caller that has itself loaded every package now in the folders, so
/// the next refresh does not load them again.
pub async fn record_package_folders_stamp(workspace: &Workspace) {
    let Some(root) = loaded_project_root(workspace).await else {
        return;
    };
    let config = workspace.config.read().await.clone();
    let fingerprint = al_project::project::package_folders_fingerprint(&root, &config);
    workspace.project_file_stamps.lock().await.packages = Some(fingerprint);
}

async fn loaded_project_root(workspace: &Workspace) -> Option<PathBuf> {
    workspace
        .project
        .read()
        .await
        .as_ref()
        .map(|project| project.root.clone())
}

/// The `app.json` and debug configuration part of [`refresh_project_files`].
async fn refresh_manifest_and_launch_files(
    workspace: &Workspace,
    root: &Path,
    stamps: &mut ProjectFileStamps,
) {
    let last = &mut stamps.files;
    // Taken before the files are read, so an edit that lands during the read
    // moves the fingerprint again and is read on the next call.
    let fingerprint = al_project::project::project_files_fingerprint(root);
    if *last == Some(fingerprint) {
        return;
    }
    // Read before the write guard is taken: most dispatchers take the read
    // guard with `try_read` and refuse the request while a writer holds it.
    let manifest = al_project::project::load_app_manifest(root);
    let (server_configs, launch_config_error) = al_project::project::load_launch_configs(root);
    let mut guard = workspace.project.write().await;
    let Some(project) = guard.as_mut().filter(|project| project.root == root) else {
        return;
    };
    match manifest {
        Ok(manifest) => {
            stamps.dependencies_changed |= project.app_json.dependencies != manifest.dependencies;
            project.app_json = manifest;
        }
        Err(error) => tracing::warn!(
            %error,
            "workspace: app.json does not load, the manifest read before stays in use"
        ),
    }
    project.server_configs = server_configs;
    project.launch_config_error = launch_config_error;
    if last.is_some() {
        tracing::info!(
            root = %root.display(),
            "workspace: app.json or a debug configuration file changed on disk and was read again"
        );
    }
    *last = Some(fingerprint);
    workspace.mark_generation_changed();
}

/// The package part of [`refresh_project_files`]: when the stamp of the
/// symbol package folders moved, list them again, load every package they
/// hold into a new symbol index and publish it with the new package list.
///
/// A package loaded before is read back from the symbol cache on disk, so
/// most of the cost is the packages that are new. A package that does not
/// load is skipped with a warning, as at startup. A folder that cannot be
/// listed leaves the packages loaded before in use, and the next call lists
/// the folders again.
async fn refresh_package_folders(
    workspace: &Workspace,
    root: &Path,
    stamps: &mut ProjectFileStamps,
) {
    if let Err(error) = reload_package_folders(workspace, root, stamps, &[]).await {
        tracing::warn!(%error, "workspace: package refresh failed, keeping the previous index");
    }
}

/// Publish downloads through the same inventory as a cold start. A download
/// can replace a rejected version even when the folder stamp hasn't changed.
pub async fn refresh_downloaded_packages(
    workspace: &Workspace,
    downloaded: &[PathBuf],
) -> Result<usize, String> {
    let Some(first) = downloaded.first() else {
        return Ok(0);
    };
    let mut stamps = workspace.project_file_stamps.lock().await;
    if workspace.package_info.is_poisoned() {
        return Err("package inventory lock is poisoned".into());
    }
    let root = loaded_project_root(workspace)
        .await
        .ok_or_else(|| format!("no project loaded for {}", first.display()))?;
    reload_package_folders(workspace, &root, &mut stamps, downloaded).await
}

async fn reload_package_folders(
    workspace: &Workspace,
    root: &Path,
    stamps: &mut ProjectFileStamps,
    downloaded: &[PathBuf],
) -> Result<usize, String> {
    let config = workspace.config.read().await.clone();
    // Taken before the folders are listed, so a package that lands while
    // they load moves the stamp again and is loaded on the next call.
    let fingerprint = al_project::project::package_folders_fingerprint(root, &config);
    if downloaded.is_empty() && !stamps.dependencies_changed {
        // No stamp yet, so the packages loaded with the project stay in use.
        if *stamps.packages.get_or_insert(fingerprint) == fingerprint {
            return Ok(0);
        }
    }
    let mut project = workspace
        .project
        .read()
        .await
        .clone()
        .ok_or("project unloaded")?;
    let (
        staged_project,
        symbols,
        WorkspacePackages {
            info,
            failures,
            diagnostics,
        },
    ) = tokio::task::spawn_blocking(move || {
        let symbols = SymbolIndex::new();
        let packages = load_workspace_packages(&mut project, &config, &symbols)?;
        symbols.load_runtime_enums();
        Ok::<_, al_project::errors::DiscoveryError>((project, symbols, packages))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;

    // Ordinary folder refreshes tolerate unreadable neighbours. A failed
    // download batch must leave the live generation and stamp untouched.
    let mut loaded = 0;
    if !downloaded.is_empty() {
        let mut indexed: std::collections::HashSet<_> =
            symbols.loaded_package_paths().into_iter().collect();
        for path in downloaded {
            if let Some(failure) = failures.iter().find(|failure| failure.path == *path) {
                return Err(format!("{}: {}", path.display(), failure.message));
            }
            let actual = path
                .canonicalize()
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if indexed.remove(&actual) {
                loaded += 1;
            }
        }
    }
    for failure in &failures {
        tracing::warn!(
            path = %failure.path.display(),
            message = %failure.message,
            "workspace: skipping unreadable symbol package"
        );
    }
    let mut guard = workspace.project.write().await;
    let Some(project) = guard.as_mut().filter(|project| project.root == root) else {
        return Err("project changed during package refresh".into());
    };
    // The manifest and the debug configuration stay as the other part of
    // the refresh read them.
    project.packages_dir = staged_project.packages_dir;
    project.packages = staged_project.packages;
    workspace.symbols.replace_with(&symbols);
    let failed_packages = failures.len();
    let package_count = info.len();
    workspace.publish_package_inventory(info, failures, diagnostics);
    workspace.invalidate_insight_graph();
    workspace.mark_package_generation_changed();
    workspace.mark_generation_changed();
    // Stored after the publish. A listing or worker failure returns above
    // before this line, so the stamp stays and the next call tries again.
    stamps.packages = Some(fingerprint);
    stamps.dependencies_changed = false;
    tracing::info!(
        root = %root.display(),
        packages = package_count,
        failed_packages,
        symbols = workspace.symbols.len(),
        "workspace: the symbol package folders changed on disk and their packages were loaded again"
    );
    Ok(loaded)
}

/// What [`al_source::file_index::read_source`] answered for one file.
pub type DiskRead =
    Result<Option<al_source::file_index::SourceText>, al_source::file_index::ScanError>;

/// Apply files the editor reported changed on disk and does not have open:
/// source re-indexes the file, `None` drops it, and a failed read drops it and
/// records the file as missing from the index. Then invalidate what was
/// derived from them, as [`refresh_workspace_files`] does.
pub fn apply_disk_changes(workspace: &Workspace, changes: Vec<(PathBuf, DiskRead)>) {
    if changes.is_empty() {
        return;
    }
    for (path, read) in changes {
        match read {
            Ok(Some(source)) => workspace.file_index.add_source(path, source),
            Ok(None) => workspace.file_index.remove_file(&path),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "workspace: changed AL file not read");
                workspace.file_index.record_unread_file(&path, &error);
            }
        }
    }
    forget_vanished_workspace_objects(workspace);
    workspace.symbols.invalidate_all_composed();
    workspace.invalidate_insight_graph();
    workspace.mark_generation_changed();
}

/// One file the editor reported changed on disk, read and parsed by
/// [`stage_disk_changes`] outside the generation lock.
pub struct StagedDiskChange {
    pub path: PathBuf,
    /// The index entry of the file when it was read. Another writer that
    /// replaced it since makes this read stale.
    indexed: Option<Arc<(String, tree_sitter::Tree)>>,
    read: StagedRead,
}

enum StagedRead {
    Unchanged,
    Confirmed(al_source::file_index::FileMetadata),
    Manifest(al_source::file_index::StagedManifest),
    Source {
        staged: al_source::file_index::StagedSource,
        bytes: usize,
    },
    Removed,
    Unread(al_source::file_index::ScanError),
}

/// Read and parse each of `changes` (`(path, deleted)`), without the
/// generation lock. Even unchanged reads need a check for a racing writer.
pub fn stage_disk_changes(
    workspace: &Workspace,
    changes: Vec<(PathBuf, bool)>,
) -> Vec<StagedDiskChange> {
    changes
        .into_iter()
        .map(|(path, deleted)| StagedDiskChange::read(workspace, path, deleted))
        .collect()
}

fn stage_read(workspace: &Workspace, path: &Path, deleted: bool) -> StagedRead {
    if path.file_name().is_some_and(|name| name == "app.json") {
        return workspace
            .file_index
            .stage_manifest(path)
            .map_or(StagedRead::Unchanged, StagedRead::Manifest);
    }
    if deleted {
        return StagedRead::Removed;
    }
    match al_source::file_index::read_source_with_metadata(path) {
        Ok(Some((source, metadata))) if workspace.file_index.holds_source(path, &source) => {
            StagedRead::Confirmed(metadata)
        }
        Ok(Some((source, metadata))) => StagedRead::Source {
            bytes: source.text.len(),
            staged: workspace
                .file_index
                .stage_source(path.to_path_buf(), source, Some(metadata)),
        },
        Ok(None) => StagedRead::Removed,
        Err(error) => StagedRead::Unread(error),
    }
}

impl StagedDiskChange {
    /// Read and, only if necessary, parse one file outside the generation lock.
    pub fn read(workspace: &Workspace, path: PathBuf, deleted: bool) -> Self {
        Self {
            indexed: workspace.file_index.cached_parse_entry(&path),
            read: stage_read(workspace, &path, deleted),
            path,
        }
    }

    /// Check under the publication lock. A watcher and a close can each
    /// supersede the other's read of this file.
    pub fn is_current(&self, workspace: &Workspace) -> bool {
        match (
            workspace.file_index.cached_parse_entry(&self.path),
            &self.indexed,
        ) {
            (Some(now), Some(then)) => Arc::ptr_eq(&now, then),
            (None, None) => true,
            _ => false,
        }
    }

    /// Source size after publication, or None for a removal. Under the
    /// generation write lock, refresh stale reads before budgeting them so
    /// the same bytes are checked and applied. Publish sources before manifests.
    pub fn projected_source_bytes(&mut self, workspace: &Workspace) -> Option<usize> {
        if !self.is_current(workspace) {
            *self = Self::read(workspace, self.path.clone(), false);
        }
        match &self.read {
            StagedRead::Source { bytes, .. } => Some(*bytes),
            StagedRead::Removed => None,
            StagedRead::Unread(error)
                if !matches!(
                    error,
                    al_source::file_index::ScanError::ChangedDuringScan { .. }
                ) =>
            {
                None
            }
            _ => workspace
                .file_index
                .files
                .get(&self.path)
                .map(|text| text.len()),
        }
    }

    /// A close discards the editor overlay even if a racing save made
    /// the disk read fail. Never keep a discarded buffer as a last good
    /// version. The caller has checked is_current under the write lock.
    pub fn restore_closed(
        self,
        workspace: &Workspace,
        uri: &url::Url,
    ) -> Result<(), al_source::file_index::ScanError> {
        let index = &workspace.file_index;
        if let StagedRead::Confirmed(metadata) = self.read {
            index.confirm_disk_source(&self.path, metadata);
            return Ok(());
        }
        // The discarded and restored objects can have different identities.
        on_document_close(workspace, uri);
        let result = match self.read {
            StagedRead::Unread(error) => {
                index.remove_file(&self.path);
                index.record_unread_file(&self.path, &error);
                Err(error)
            }
            read => {
                read.publish(index, &self.path);
                Ok(())
            }
        };
        on_document_close(workspace, uri);
        result
    }
}

enum Published {
    Unchanged,
    Source,
    Manifest,
}

impl StagedRead {
    fn publish(self, index: &FileIndex, path: &Path) -> Published {
        match self {
            Self::Unchanged => return Published::Unchanged,
            Self::Confirmed(metadata) => {
                index.confirm_disk_source(path, metadata);
                return Published::Unchanged;
            }
            Self::Manifest(change) => {
                return if index.apply_manifest(change) {
                    Published::Manifest
                } else {
                    Published::Unchanged
                };
            }
            Self::Source { staged, .. } => index.add_staged(staged),
            Self::Removed => index.remove_file(path),
            Self::Unread(error) => {
                tracing::warn!(path = %path.display(), %error, "workspace: changed AL file not read");
                index.record_unread_file(path, &error);
            }
        }
        Published::Source
    }
}

/// Publish `changes` that [`stage_disk_changes`] read, as
/// [`apply_disk_changes`] does, and return how many were applied. The caller
/// holds the generation write lock and has left out the files it must not
/// change. A file whose index entry another writer replaced since it was
/// read is read again here.
pub fn apply_staged_disk_changes(workspace: &Workspace, changes: Vec<StagedDiskChange>) -> usize {
    let mut applied = 0;
    let mut settings_changed = false;
    for change in changes {
        let read = if change.is_current(workspace) {
            change.read
        } else {
            stage_read(workspace, &change.path, false)
        };
        match read.publish(&workspace.file_index, &change.path) {
            Published::Unchanged => continue,
            Published::Manifest => settings_changed = true,
            Published::Source => {}
        }
        applied += 1;
    }
    if settings_changed {
        let index = &workspace.file_index;
        for uri in workspace.documents.open_uris() {
            let Ok(path) = uri.to_file_path() else {
                continue;
            };
            if is_virtual_package_file(&path) {
                continue;
            }
            let symbols = index.preprocessor_symbols_for(&path);
            if workspace.documents.preprocessor_symbols(&uri) == symbols {
                continue;
            }
            // Include tabs with no directives yet. Their next edit may add one.
            if workspace
                .documents
                .get_text_arc(&uri)
                .is_some_and(|text| index.holds_text(&path, &text))
            {
                reuse_indexed_parse(workspace, index, &uri, &path);
            } else {
                workspace.documents.set_preprocessor_symbols(&uri, symbols);
            }
        }
    }
    if applied > 0 {
        forget_vanished_workspace_objects(workspace);
        workspace.symbols.invalidate_all_composed();
        workspace.invalidate_insight_graph();
        workspace.mark_generation_changed();
    }
    applied
}

/// Drop the symbol entries of workspace objects no file declares any more.
///
/// They are re-registered when the call graph is next built; until then
/// `search` kept returning an object whose file had been deleted or renamed.
fn forget_vanished_workspace_objects(workspace: &Workspace) {
    workspace
        .symbols
        .retain_package_entries("workspace", |entry| {
            workspace
                .file_index
                .find_by_object_name(&entry.name)
                .is_some()
        });
}

/// Invalidate the composed symbol cache when a file is closed.
///
/// Only handles symbol cache invalidation — the decision about whether to remove
/// the file from the file index (based on `diagnostics_scope`) is left to the
/// caller (`al-lsp`), which has access to config and transport concerns.
pub fn on_document_close(workspace: &Workspace, uri: &url::Url) {
    if let Ok(path) = uri.to_file_path() {
        if is_virtual_package_file(&path) {
            // Not in the file index: closing it changes no workspace state.
            return;
        }
        let objects = workspace.file_index.object_infos_in(&path);
        if objects.is_empty() {
            workspace.symbols.invalidate_all_composed();
        }
        // Every object the file declares, not only the first.
        for info in &objects {
            workspace.symbols.invalidate_composed(&info.name);
        }
        // Same reason as on_document_change: an extension's base object is
        // cached under its own name, which the loop above does not reach (neon-05).
        if objects
            .iter()
            .any(|info| info.kind.to_ascii_lowercase().ends_with("extension"))
        {
            workspace.symbols.invalidate_all_composed();
        }
    } else {
        workspace.symbols.invalidate_all_composed();
    }
    // Same reason as on_document_change: file leaving the index changes
    // the call/reference graph topology.
    workspace.invalidate_insight_graph();
    workspace.mark_generation_changed();
}

#[cfg(test)]
mod review_a2_tests;
#[cfg(test)]
mod source_cache_tests;
#[cfg(test)]
mod tests;
