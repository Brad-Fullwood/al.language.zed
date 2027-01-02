//! AlServer state and LSP lifecycle.

use al_workspace::Workspace;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{watch, Mutex, RwLock};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::request::{GotoImplementationParams, GotoImplementationResponse};
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

mod document_projects;
mod restores;
mod watched_files;

use super::commands;
use super::completions;
use super::definition;
use super::diagnostics;
use super::formatting;
use super::handlers;
use super::hover;
use super::workspace;

fn internal_error(message: impl Into<std::borrow::Cow<'static, str>>) -> tower_lsp::jsonrpc::Error {
    tower_lsp::jsonrpc::Error {
        code: tower_lsp::jsonrpc::ErrorCode::InternalError,
        message: message.into(),
        data: None,
    }
}

fn content_modified_error() -> tower_lsp::jsonrpc::Error {
    tower_lsp::jsonrpc::Error {
        // LSP ContentModified: the client may retry against its current text.
        code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32801),
        message: "workspace changed while the request was being processed".into(),
        data: None,
    }
}

/// Give local diagnostics a short pause for a burst of keystrokes. The
/// compiler bridge and transaction graph still wait for a longer pause.
const EDIT_NATIVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);
const EDIT_COMPILER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);

/// Group notifications from Save All, formatting, disk watchers and tab
/// restores. These carry a complete snapshot without a typing delay.
const PROJECT_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);

/// Settings changes can arrive over a longer burst.
const PROJECT_SEMANTIC_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(1);

/// Local checks keep the edited tab responsive. Give a burst of changes
/// to declarations time to settle before checking callers in other files.
const PROJECT_EDIT_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Debounce delay for the whole-workspace republish used by
/// `diagnosticsScope: "project"`.
///
/// That pass recomputes syntax diagnostics for *every* indexed file, so running
/// it on the per-keystroke debounce made each typing pause O(workspace). The
/// changed file refreshes on its own timers; the project-wide
/// generation follows a typing burst (and every save).
const WORKSPACE_DIAGNOSTICS_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(5);

/// How many times a read request recomputes its answer after the workspace
/// generation moved under it. See [`AlServer::offload_after_ready`].
const MAX_OFFLOAD_ATTEMPTS: u32 = 3;

/// Local highlights and outlines read the active tab and need not wait
/// for the disk of a different tab that just closed.
enum ReadScope {
    Document,
    Workspace,
}

/// The files the server asks the client to watch: the `.al` sources, and the
/// project files [`al_workspace::refresh_manifest_files`] reads.
const WATCHED_FILE_GLOBS: [&str; 4] = [
    "**/*.al",
    "**/app.json",
    "**/.zed/debug.json",
    "**/.vscode/launch.json",
];

/// Every `al.*` command the server advertises in `executeCommandProvider` and
/// handles in [`AlServer::execute_command`]. Single source of truth: the
/// capability list and the dispatch both derive from this slice, and the
/// CodeLens commands (`al.findReferences`, `al.showProfiler`, `al.runTest`)
/// must all appear here so no clickable lens is a dead no-op. The
/// `code_lens` test asserts `LENS_COMMAND_IDS ⊆ SUPPORTED_COMMANDS`.
pub(crate) const SUPPORTED_COMMANDS: &[&str] = &[
    "al.downloadSymbols",
    "al.downloadSymbolsServer",
    "al.downloadSymbolsNuget",
    "al.clearSymbolCache",
    "al.formatFile",
    "al.lintFile",
    "al.getStatus",
    "al.doctor",
    "al.reindex",
    "al.compile",
    "al.applyRecommendedSettings",
    // Keep CodeLens-backed commands in sync with
    // `al_analysis::queries::code_lens::LENS_COMMAND_IDS`.
    "al.findReferences",
    "al.showProfiler",
    "al.runTest",
    "al.showSubscribers",
    "al.showEventSource",
    "al.showReport",
    "al.sortMembers",
];

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunnablesParams {
    text_document: TextDocumentIdentifier,
    #[serde(default)]
    position: Option<Position>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Runnable {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<LocationLink>,
    kind: &'static str,
    args: ShellRunnableArgs,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ShellRunnableArgs {
    environment: std::collections::HashMap<String, String>,
    cwd: std::path::PathBuf,
    program: String,
    args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceInitState {
    Initializing,
    Ready,
    Failed(String),
}

/// A concurrent reindex can already have published Ready. Only the task
/// that transitions startup to Failed may withdraw the startup preview.
fn fail_startup(state: &watch::Sender<WorkspaceInitState>, message: String) -> bool {
    state.send_if_modified(|current| {
        if !matches!(current, WorkspaceInitState::Initializing) {
            return false;
        }
        *current = WorkspaceInitState::Failed(message);
        true
    })
}

/// Shared cancellation state for every task owned by one LSP session.
///
/// tower-lsp closes its client transport as soon as it receives `exit`, but
/// workspace initialization and debounced diagnostics run in tasks outside the
/// request that spawned them. A JoinHandle abort is still useful for prompt
/// shutdown, but it is not a sufficient transport-safety contract: a task can
/// be between handle publication and cancellation, or already executing a
/// ready future. Every background path therefore observes this state before it
/// sends anything to the client.
#[derive(Clone, Debug, Default)]
pub(crate) struct LspSessionState {
    cancelled: Arc<AtomicBool>,
    ended: Arc<tokio::sync::Notify>,
    /// Latest workspace generation that required a new project compilation.
    /// Opening a saved tab or editing only a procedure body can advance the
    /// workspace without invalidating the compiler's results in other files.
    project_inputs_revision: Arc<AtomicU64>,
    /// File and project publishers share the last verified transaction list.
    pub(crate) transaction_cache:
        Arc<Mutex<std::collections::HashMap<Url, diagnostics::CachedTransactions>>>,
}

impl LspSessionState {
    pub(super) fn compiler_inputs_changed_since(&self, revision: u64) -> bool {
        self.project_inputs_revision.load(Ordering::Acquire) > revision
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.ended.notify_waiters();
    }

    pub(crate) async fn until_cancelled(&self) {
        let ended = self.ended.notified();
        if !self.is_cancelled() {
            ended.await;
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// The language server as tower-lsp holds it.
///
/// The state lives behind an `Arc` so that work which outlives a handler, such
/// as the debounced diagnostics of an edit, can hold the whole server and run
/// the same compiler pass as an open or a save.
pub struct AlLsp(Arc<AlServer>);

impl AlLsp {
    pub fn new(client: Client) -> Self {
        Self(Arc::new(AlServer::new(client)))
    }

    pub(crate) fn startup_pass(
        &self,
        ready: Arc<watch::Sender<Option<bool>>>,
    ) -> Arc<diagnostics::StartupPass> {
        let pass = Arc::new(diagnostics::StartupPass::new(&self.0, ready));
        // An opening tab and the initial snapshot can finish in either order.
        // Only initialization owns the preview and its rollback information.
        let _ = self.initial_pass.set(Arc::downgrade(&pass));
        pass
    }

    async fn runnables(&self, params: RunnablesParams) -> Result<Vec<Runnable>> {
        self.0.runnables(params).await
    }
}

impl AlLsp {
    /// Schedule both phases from the same edit. Local syntax and lint can
    /// arrive while the compiler is still waiting for typing to settle.
    ///
    /// A newer keystroke aborts the pending run for the same document, so only
    /// the last one in a burst does the work. Other documents keep theirs. The
    /// lock on `diag_tasks` spans abort, spawn and store, so two interleaved
    /// edits cannot both spawn a run.
    pub(crate) async fn schedule_diagnostics(&self, uri: Url) {
        self.queue_diagnostics(uri, None).await;
    }

    /// Opens and saves use their exact snapshot immediately. Edits read the
    /// settled snapshot after the debounce. All share the same cancellation
    /// slot, including on close and session shutdown.
    async fn queue_diagnostics(
        &self,
        uri: Url,
        immediate: Option<(Arc<String>, i32, diagnostics::FileTrigger)>,
    ) {
        if crate::server::diagnostics::is_cache_path(&uri) {
            tracing::debug!(uri = %uri, "schedule_diagnostics: skipping cache file");
            return;
        }

        let mut guard = self.diag_tasks.lock().await;
        // A save can yield while queuing the project pass. A new edit or
        // reopen keeps its task even if the old save arrives here last.
        if let Some((text, version, _)) = &immediate {
            if !diagnostics::snapshot_is_current(&self.workspace, &uri, text, *version) {
                return;
            }
        }
        guard.retain(|_, handle| !handle.is_finished());
        if let Some(old) = guard.remove(&uri) {
            old.abort();
        }

        let server = Arc::clone(&self.0);
        let uri_key = uri.clone();
        let queued = tokio::time::Instant::now();
        let handle = tokio::spawn(crate::server::cancel::cancellable(async move {
            let (text, version, trigger) = match immediate {
                Some(snapshot) => snapshot,
                None => {
                    tokio::time::sleep_until(queued + EDIT_NATIVE_DEBOUNCE).await;
                    let Some((text, version)) =
                        server.workspace.documents.get_text_and_client_version(&uri)
                    else {
                        return;
                    };
                    (
                        text,
                        version,
                        diagnostics::FileTrigger::Edit(queued + EDIT_COMPILER_DEBOUNCE),
                    )
                }
            };
            diagnostics::publish_queued_diagnostics(&server, &uri, text, version, trigger).await;
        }));

        guard.insert(uri_key, handle);
    }
}

// Weak references let the editor close or replace even a large buffer
// while another compilation is in progress. Versions can repeat on reopen.
type SavedFiles = std::collections::HashMap<Url, (std::sync::Weak<String>, i32)>;

fn is_project_source(uri: &Url) -> bool {
    uri.to_file_path().is_ok_and(|path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
            && !al_workspace::is_virtual_package_file(&path)
    })
}

enum ProjectChange {
    Edit { compiler: bool },
    Refresh,
    Disk,
    Save(Url, Arc<String>, i32),
}

fn project_edit(
    config: &al_project::config::AlConfig,
    uri: &Url,
    scope: al_syntax::parser::EditScope,
) -> Option<ProjectChange> {
    if config.diagnostics_trigger != al_project::config::DiagnosticsTrigger::Continuous
        || config.diagnostics_scope != al_project::config::DiagnosticsScope::Project
    {
        return None;
    }
    // The Microsoft analyzers have a document pass. Custom analyzers may
    // also report a changed call in another file when declarations are stable.
    let compiler = cfg!(feature = "semantic")
        && diagnostics::project_analysis_enabled(config)
        && (scope == al_syntax::parser::EditScope::Declarations
            || config
                .code_analyzers
                .iter()
                .any(|analyzer| !al_project::analyzers::is_builtin_analyzer(analyzer)))
        && is_project_source(uri);
    Some(ProjectChange::Edit { compiler })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectPass {
    Native,
    Idle,
    Refresh,
    Disk,
}

pub(crate) struct ScheduledProjectAnalysis {
    handle: tokio::task::JoinHandle<()>,
    // Taken atomically under project_semantic_task when the pass starts.
    // Until then a newer notification inherits every outstanding save.
    pending: Option<SavedFiles>,
    pass: ProjectPass,
}

impl AlLsp {
    pub(crate) async fn schedule_project_semantic(&self, delay: std::time::Duration) {
        self.queue_project_check(delay, ProjectChange::Refresh)
            .await;
    }

    async fn queue_project_check(&self, delay: std::time::Duration, change: ProjectChange) {
        use ProjectPass::{Disk, Idle, Native, Refresh};

        let mut slot = self.project_semantic_task.lock().await;
        if !matches!(change, ProjectChange::Edit { compiler: false }) {
            // Record the change even when a pending save absorbs the edit.
            // An older per-file compile may return after that save finishes.
            self.session
                .project_inputs_revision
                .store(self.workspace.generation_revision(), Ordering::Release);
        }
        let pending_pass = slot
            .as_ref()
            .filter(|check| check.pending.is_some())
            .map(|check| check.pass);
        // Saves, watchers and settings already take the latest buffers
        // when they claim the slot. A keystroke must not postpone them.
        // A body edit cannot change what callers see. Keep the original
        // deadline for a pending rename even if the user keeps typing.
        let pass = match change {
            ProjectChange::Edit { compiler } => match pending_pass {
                Some(Disk | Refresh) => return,
                Some(Idle) if !compiler => return,
                _ if compiler => Idle,
                _ => Native,
            },
            ProjectChange::Refresh if pending_pass != Some(Disk) => Refresh,
            _ => Disk,
        };
        let mut pending = slot
            .take()
            .and_then(|previous| {
                let saves = previous.pending?;
                previous.handle.abort();
                Some(saves)
            })
            .unwrap_or_default();
        if let ProjectChange::Save(uri, text, version) = change {
            if diagnostics::snapshot_is_current(&self.workspace, &uri, &text, version) {
                pending.insert(uri, (Arc::downgrade(&text), version));
            }
        }
        let delay = match pass {
            Native | Idle | Refresh => delay,
            Disk => delay.min(PROJECT_SAVE_DEBOUNCE),
        };
        let server = Arc::clone(&self.0);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if server.session.is_cancelled() {
                return;
            }
            if pass == Native {
                // Keep this task replaceable so the next edit also stops a
                // running native walk between files.
                crate::server::cancel::cancellable(diagnostics::publish_workspace_diagnostics(
                    &server,
                ))
                .await;
                return;
            }
            let check = server.run_queued_project_check();
            if pass != Disk {
                // A refresh can absorb a pending edit, including in a
                // workspace without the Microsoft compiler.
                if !check.await
                    && !server.session.is_cancelled()
                    && server.workspace.config.read().await.diagnostics_scope
                        == al_project::config::DiagnosticsScope::Project
                {
                    diagnostics::publish_workspace_diagnostics(&server).await;
                }
                return;
            }

            // A warm compiler pass publishes native results too. If it fails
            // or is still busy (including a cold startup ahead of us), show
            // native feedback without waiting for that compiler or another
            // edit. Dropping the preview stops its walk between files.
            let preview = async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                diagnostics::publish_workspace_diagnostics(&server).await;
            };
            tokio::pin!(check);
            tokio::select! {
                published = &mut check => {
                    if !published && !server.session.is_cancelled() {
                        diagnostics::publish_workspace_diagnostics(&server).await;
                    }
                }
                () = crate::server::cancel::cancellable(preview) => { check.await; }
            }
        });
        *slot = Some(ScheduledProjectAnalysis {
            handle,
            pending: Some(pending),
            pass,
        });
    }
}

impl AlServer {
    /// The caller holds the generation write lock. An unchanged fingerprint
    /// leaves the generation alone, so ordinary commands do not restart scans.
    async fn refresh_disk_manifest(&self) {
        let before = self.workspace.generation_revision();
        al_workspace::refresh_manifest_files(&self.workspace).await;
        if self.workspace.generation_revision() != before {
            self.init_controls.note_disk_publication();
        }
    }

    /// Use the same saved-buffer queue and native fallback as a disk change.
    /// A concurrent save keeps its pending files and a running pass can finish.
    pub(super) async fn recheck_after_reindex(self: Arc<Self>) {
        AlLsp(self)
            .queue_project_check(std::time::Duration::ZERO, ProjectChange::Disk)
            .await;
    }

    /// True if no native fallback is needed. One compiler call can run
    /// while the next burst accumulates behind its permit.
    async fn run_queued_project_check(&self) -> bool {
        let _running = self.project_semantic_running.lock().await;
        // An abort can race with acquiring the running permit. Only the
        // task still in the slot can claim its saves and start a pass.
        let Some((pass, saves)) = self
            .project_semantic_task
            .lock()
            .await
            .as_mut()
            .filter(|check| check.handle.id() == tokio::task::id())
            .and_then(|check| Some((check.pass, check.pending.take()?)))
        else {
            return true;
        };
        if self.session.is_cancelled() {
            return true;
        }
        if pass == ProjectPass::Idle {
            let config = self.workspace.config.read().await;
            if config.diagnostics_trigger != al_project::config::DiagnosticsTrigger::Continuous
                || !diagnostics::project_analysis_enabled(&config)
            {
                return true;
            }
        }
        let published = diagnostics::run_project_semantic_analysis(self, None).await;
        // A missing toolchain or invalid analyzer setting can prevent the
        // pass. A successful compilation may also skip a file outside the
        // project. Preserve the ordinary per-file path in both cases.
        for (uri, (text, version)) in saves {
            if self.session.is_cancelled() {
                return true;
            }
            let Some(text) = text.upgrade() else { continue };
            if !published || !diagnostics::compiled_buffer_is_current(self, &uri, &text).await {
                diagnostics::publish_diagnostics(self, &uri, text, version).await;
            }
        }
        published
    }
}

/// Start the compiler as soon as the initial package set is published,
/// alongside native diagnostics. A completed symbol download can publish
/// another package set while that pass runs. Recheck once for the newest
/// set, even if the initialisation task has dropped its last sender.
async fn run_startup_diagnostics<F: std::future::Future<Output = ()>>(
    init: impl std::future::Future<Output = ()>,
    mut ready: watch::Receiver<Option<bool>>,
    mut compile: impl FnMut(bool) -> F,
) {
    let first = async {
        let run = ready
            .wait_for(Option::is_some)
            .await
            .is_ok_and(|start| *start == Some(true));
        if run {
            compile(true).await;
        }
    };
    tokio::join!(init, first);
    let downloaded = {
        let latest = ready.borrow_and_update();
        latest.has_changed() && *latest == Some(true)
    };
    if downloaded {
        compile(false).await;
    }
}

impl std::ops::Deref for AlLsp {
    type Target = AlServer;

    fn deref(&self) -> &AlServer {
        &self.0
    }
}

/// Register all paths before yielding. A missing entry also supersedes a
/// read, since the newer batch may already have finished. Dropping a
/// cancelled handler releases its remaining registrations.
struct WatchedBatch {
    server: Arc<AlServer>,
    number: u64,
}

impl Drop for WatchedBatch {
    fn drop(&mut self) {
        self.server
            .watched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .retain(|_, newest| *newest != self.number);
    }
}

pub struct AlServer {
    pub(crate) client: Client,
    pub(crate) workspace: Arc<Workspace>,
    document_projects: Arc<Mutex<document_projects::DocumentProjects>>,
    /// Explicit lifetime shared by request handlers and detached/background
    /// tasks. Once cancelled, no task may write to the LSP client transport.
    pub(crate) session: LspSessionState,
    /// Root URI from initialize params, used in initialized().
    pub(crate) root_uri: RwLock<Option<Url>>,
    /// Pending open and edit diagnostics tasks, keyed by document URI.
    ///
    /// The debounce is per document: a keystroke in file B must not cancel the
    /// pending diagnostics run for file A. A single shared slot did exactly
    /// that, leaving A with stale squiggles until its next edit or save.
    pub(crate) diag_tasks: Mutex<std::collections::HashMap<Url, tokio::task::JoinHandle<()>>>,
    /// The bridge serializes compiler calls. Allow one call to prepare while
    /// another runs, without queuing a project snapshot per open document.
    pub(crate) semantic_slots: tokio::sync::Semaphore,
    /// One whole-project queue. Compiler passes also publish native diagnostics.
    pub(crate) project_semantic_task: Mutex<Option<ScheduledProjectAnalysis>>,
    /// Held while a whole-project pass runs. A scheduled pass waits for it
    /// before it counts as started.
    pub(crate) project_semantic_running: Arc<Mutex<()>>,
    /// Handle to the background workspace initialisation task.
    /// workspace init runs async so initialized() returns promptly.
    pub(crate) init_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// JoinHandle for the most recent al.reindex background task.
    /// Stored so a second al.reindex can abort an in-flight previous run.
    pub(crate) reindex_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Guard against double-initialization.
    /// Zed may send `initialized` twice when opening multiple worktrees.
    /// CAS ensures workspace init runs only once per server instance.
    pub(crate) init_done: AtomicBool,
    initial_pass: std::sync::OnceLock<std::sync::Weak<diagnostics::StartupPass>>,
    /// Observable workspace-initialization state. A watch channel provides an
    /// atomic snapshot plus race-free change notification, and preserves the
    /// actual failure reason instead of collapsing failed initialization into
    /// the same boolean as success.
    pub(crate) workspace_init_state: watch::Sender<WorkspaceInitState>,
    /// Settings-prompt flag and build lock for this server's initialization.
    /// Kept per server so two servers in one process do not share them.
    pub(crate) init_controls: Arc<workspace::InitControls>,
    /// The trust fingerprint this server's configuration was gated at, and
    /// the probing stamp and analyzers its semantic passes reuse.
    pub(crate) trust_cache: Arc<crate::server::trust_cache::TrustCache>,
    /// The number of the newest watched file notification for each path
    /// whose change is not yet published, and the last number given out.
    pub(crate) watched: std::sync::Mutex<(u64, std::collections::HashMap<std::path::PathBuf, u64>)>,
    /// The cancel flag of the running code action request per document. A
    /// newer request for the document sets the older one's, which stops its
    /// Make Local caller scan. A request sets its own flag when it ends or is
    /// dropped and then removes its entry, and `did_close` removes the entry.
    pub(crate) code_action_cancels:
        std::sync::Mutex<std::collections::HashMap<Url, al_project::cancel::CancelFlag>>,
    /// Pause tests between computing action ranges and assigning versions.
    #[cfg(test)]
    pub(crate) code_action_hold: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
    /// Tests hold the code lens count here: two waits, one when it starts
    /// and one before it runs.
    #[cfg(test)]
    pub(crate) code_lens_hold: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
    /// Set the first time we report a persistent semantic-bridge failure
    /// (`Timeout` / `Poisoned`) to the user, so subsequent file opens with
    /// the same broken bridge don't spam `window/showMessage(WARNING)`.
    pub(crate) semantic_failure_reported: AtomicBool,
    /// Whether the client advertised `textDocument.definition.linkSupport`.
    /// The LSP spec only permits a `LocationLink[]` go-to-definition response
    /// when this is set; otherwise the server must return a plain `Location[]`.
    /// Captured from the `initialize` capabilities.
    pub(crate) definition_link_support: AtomicBool,
    /// Whether the client can register `workspace/didChangeWatchedFiles`
    /// dynamically, so files changed outside the editor reach the index.
    pub(crate) watched_files_registration: AtomicBool,
    /// Whether the client advertised
    /// `textDocument.documentSymbol.hierarchicalDocumentSymbolSupport`. The LSP
    /// spec only permits the nested `DocumentSymbol[]` response when this is set;
    /// otherwise the server must return a flat `SymbolInformation[]`. Captured
    /// from the `initialize` capabilities.
    pub(crate) document_symbol_hierarchical: AtomicBool,
    /// Whether the client shows `$/progress` work-done progress
    /// (`window.workDoneProgress`).
    pub(crate) work_done_progress: AtomicBool,
    /// At most one outstanding work-done progress exchange per editor.
    pub(crate) project_progress: Arc<Mutex<()>>,
    /// Whether the client re-requests inlay hints on
    /// `workspace/inlayHint/refresh` (`workspace.inlayHint.refreshSupport`).
    pub(crate) inlay_hint_refresh: AtomicBool,
    /// Whether the client applies `documentChanges` in a `WorkspaceEdit`
    /// (`workspace.workspaceEdit.documentChanges`). When set, edits carry the
    /// buffer version they were computed on, so the client refuses an edit
    /// made for an older buffer.
    pub(crate) versioned_edits: AtomicBool,
    /// Open documents whose didOpen text differed from the text the index
    /// held for the file. The last project pass read the index's text, so
    /// closing such a buffer needs a new pass even when it was not edited.
    opened_unlike_index: std::sync::Mutex<std::collections::HashSet<Url>>,
    restores: restores::Restores,
    /// URIs that received non-empty project-scope diagnostics in the previous
    /// complete publication. The next generation clears only entries that
    /// became clean instead of sending empty arrays for every indexed file.
    pub(crate) workspace_diagnostic_uris: Arc<Mutex<std::collections::HashSet<Url>>>,
    /// Latest semantic-bridge diagnostics keyed by the exact open-document
    /// snapshot they were computed from. Project-scope native refreshes merge
    /// these without repeating multi-second bridge calls.
    pub(crate) semantic_diagnostic_cache:
        Arc<Mutex<std::collections::HashMap<Url, diagnostics::CachedSemanticDiagnostics>>>,
    /// The pending debounced call graph pass per document.
    pub(crate) transaction_tasks:
        Arc<Mutex<std::collections::HashMap<Url, tokio::task::JoinHandle<()>>>>,
    /// The AL settings from `initializationOptions`. A configuration change
    /// starts from the defaults and these, so a key the editor removes goes
    /// back to its start value.
    pub(crate) initial_al_settings: tokio::sync::RwLock<serde_json::Value>,
}

impl AlServer {
    /// Construct a server bound to `client`.
    ///
    /// Public so black-box transport tests can build a real
    /// `LspService`/`Server` pair (see `tests/lsp_transport.rs`).
    pub fn new(client: Client) -> Self {
        let workspace = Arc::new(Workspace::new());
        let (workspace_init_state, _initial_receiver) =
            watch::channel(WorkspaceInitState::Initializing);
        let session = LspSessionState::default();

        // Register a notify sink so bridge failures reach the user.
        let sink_client = client.clone();
        let sink_session = session.clone();
        let _ = workspace
            .notify_sink
            .set(std::sync::Arc::new(move |msg: &str| {
                if sink_session.is_cancelled() {
                    return;
                }
                let c = sink_client.clone();
                let session = sink_session.clone();
                let m = msg.to_owned();
                tokio::spawn(async move {
                    if !session.is_cancelled() {
                        c.show_message(tower_lsp::lsp_types::MessageType::WARNING, m)
                            .await;
                    }
                });
            }));

        Self {
            client,
            workspace,
            document_projects: Default::default(),
            session,
            root_uri: RwLock::new(None),
            diag_tasks: Mutex::new(std::collections::HashMap::new()),
            semantic_slots: tokio::sync::Semaphore::new(2),
            project_semantic_task: Mutex::new(None),
            project_semantic_running: Arc::new(Mutex::new(())),
            init_task: Mutex::new(None),
            reindex_task: Mutex::new(None),
            init_done: AtomicBool::new(false),
            initial_pass: std::sync::OnceLock::new(),
            workspace_init_state,
            init_controls: Arc::new(workspace::InitControls::default()),
            trust_cache: Arc::default(),
            watched: std::sync::Mutex::default(),
            code_action_cancels: std::sync::Mutex::default(),
            #[cfg(test)]
            code_action_hold: std::sync::Mutex::default(),
            #[cfg(test)]
            code_lens_hold: std::sync::Mutex::default(),
            semantic_failure_reported: AtomicBool::new(false),
            definition_link_support: AtomicBool::new(false),
            watched_files_registration: AtomicBool::new(false),
            document_symbol_hierarchical: AtomicBool::new(false),
            work_done_progress: AtomicBool::new(false),
            project_progress: Arc::default(),
            inlay_hint_refresh: AtomicBool::new(false),
            versioned_edits: AtomicBool::new(false),
            opened_unlike_index: std::sync::Mutex::new(std::collections::HashSet::new()),
            restores: restores::Restores::default(),
            workspace_diagnostic_uris: Arc::new(Mutex::new(std::collections::HashSet::new())),
            semantic_diagnostic_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            transaction_tasks: Arc::new(Mutex::new(std::collections::HashMap::new())),
            initial_al_settings: tokio::sync::RwLock::new(serde_json::Value::Null),
        }
    }

    /// Atomically check whether we've already shown the user a bridge-broken
    /// notification this session, and if not, set the flag.
    ///
    /// Returns `true` exactly once per server session, so callers can fire a
    /// `window/showMessage(WARNING)` without spamming the user across many
    /// open files when the bridge is poisoned.
    pub(crate) fn should_report_semantic_failure(&self) -> bool {
        !self
            .semantic_failure_reported
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn diagnostic_publication_state(&self) -> diagnostics::DiagnosticPublicationState {
        diagnostics::DiagnosticPublicationState {
            semantic_cache: Arc::clone(&self.semantic_diagnostic_cache),
            published_uris: Arc::clone(&self.workspace_diagnostic_uris),
            session: self.session.clone(),
            initial_pass: self.initial_pass.get().cloned().unwrap_or_default(),
            startup: None,
            reindex: std::sync::Weak::new(),
        }
    }

    /// Wait for a usable workspace generation. Initialization failures and
    /// timeouts are request errors: serving an empty/partial answer would make
    /// a broken startup indistinguishable from a valid "no result".
    async fn await_ready(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>> {
        let mut receiver = self.workspace_init_state.subscribe();
        let wait = async {
            loop {
                let state = receiver.borrow().clone();
                match state {
                    WorkspaceInitState::Ready => return Ok(()),
                    WorkspaceInitState::Failed(error) => {
                        return Err(internal_error(format!(
                            "AL workspace initialization failed: {error}"
                        )));
                    }
                    WorkspaceInitState::Initializing => {}
                }
                receiver.changed().await.map_err(|_| {
                    internal_error("AL workspace initialization state channel closed")
                })?;
            }
        };

        match tokio::time::timeout(std::time::Duration::from_secs(30), wait).await {
            Ok(result) => result?,
            Err(_) => {
                tracing::error!(
                    "await_ready: timed out after 30s waiting for workspace initialization"
                );
                return Err(internal_error(
                    "AL workspace initialization timed out after 30 seconds",
                ));
            }
        }
        Ok(self.workspace.generation_lock.read().await)
    }

    /// Wait until workspace initialization has published the toolchain/project
    /// generation needed by semantic phase two.
    ///
    /// `didOpen` intentionally publishes native phase-one diagnostics before
    /// this wait. Without the wait, a fast open can call `get_or_init_bridge`
    /// before toolchain discovery stores its result, observe `None`, and never
    /// retry semantic analysis for that document.
    pub(crate) async fn await_semantic_workspace(&self) -> std::result::Result<(), String> {
        let generation = self
            .await_ready()
            .await
            .map_err(|error| error.message.into_owned())?;
        drop(generation);
        Ok(())
    }

    pub(crate) async fn ensure_builtins_loaded(&self) -> Result<()> {
        let poisoned = match self.workspace.builtins.read() {
            Ok(builtins) if !builtins.is_empty() => return Ok(()),
            Ok(_) => false,
            Err(_) => true,
        };

        match al_workspace::fetch_builtins(&self.workspace).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "Failed to load built-in types via bridge");
                self.client
                    .show_message(
                        MessageType::WARNING,
                        format!("Failed to load AL built-in types: {error}"),
                    )
                    .await;
            }
        }
        if poisoned {
            return Err(internal_error(
                "built-in type catalog is poisoned and no fresh semantic payload was available",
            ));
        }
        Ok(())
    }

    /// The package index may still be loading, but a local answer must see
    /// every edit queued before this request. Join the same fair lock as
    /// didChange, then release it before running the query.
    async fn startup_snapshot(&self, uri: &Url) -> Option<(Arc<String>, i32)> {
        if !matches!(
            *self.workspace_init_state.borrow(),
            WorkspaceInitState::Initializing
        ) {
            return None;
        }
        let _generation = self.workspace.generation_lock.read().await;
        self.workspace.documents.get_text_and_client_version(uri)
    }

    /// Wait for a usable workspace generation, then release the read guard and
    /// return the document snapshot the request will be served from.
    ///
    /// Holding the generation read guard across an awaited semantic-bridge call
    /// (up to the 5 s bridge timeout) queues a `did_change` writer behind it on
    /// tokio's fair `RwLock`, which in turn blocks every later reader — one slow
    /// bridge hover stalled typing and every other request. The snapshot lets
    /// the caller detect a document that moved on under it instead.
    async fn snapshot_after_ready(&self, uri: &Url) -> Result<Option<(Arc<String>, i32)>> {
        // The first request after a tab closes can depend on a declaration
        // that is still being restored from disk in that other tab.
        let generation = self.await_indexed(Some(uri)).await?;
        let snapshot = self.workspace.documents.get_text_and_client_version(uri);
        drop(generation);
        Ok(snapshot)
    }

    /// Wait for a usable workspace generation, run `work` on the blocking pool
    /// with the generation read guard released, and recompute it if the
    /// workspace moved on while it ran.
    ///
    /// `tokio::sync::RwLock` is fair: a read guard held across an await queues
    /// `did_change`'s writer behind it, and every later reader behind that
    /// writer. A whole-workspace walk under the guard therefore froze typing
    /// for as long as the walk took, and the editor's text and the server's
    /// diverged meanwhile. The guard is released first and
    /// `generation_revision` compared afterwards, so a result computed across a
    /// generation swap is never returned as current.
    ///
    /// Answering such a pass with `ContentModified` made a read request fail
    /// for a swap that had nothing to do with it: `did_close` bumps the
    /// generation twice (once on close, once when the saved file has been read
    /// back), and a `documentSymbol` or `workspace/symbol` issued right after a
    /// close landed on the second bump. The invalidated pass is recomputed
    /// against the new generation instead. The retry is bounded, and once the
    /// bound is reached the newest computed result is returned: a read request
    /// must produce an answer even while the workspace keeps churning.
    async fn offload_after_ready<T, F>(
        &self,
        what: &'static str,
        scope: ReadScope,
        work: F,
    ) -> Result<T>
    where
        F: Fn() -> T + Send + Sync + 'static,
        T: Send + 'static,
    {
        let work = Arc::new(work);
        let mut newest = None;
        for attempt in 1..=MAX_OFFLOAD_ATTEMPTS {
            let generation = match scope {
                ReadScope::Document => self.await_ready().await?,
                ReadScope::Workspace => self.await_indexed(None).await?,
            };
            let revision = self.workspace.generation_revision();
            drop(generation);

            let pass = Arc::clone(&work);
            // A request the client cancels drops this future, which sets the
            // flag the file walks check between files.
            let result = crate::server::cancel::cancellable(async move {
                crate::server::cancel::spawn_blocking(move || pass()).await
            })
            .await
            .map_err(|error| internal_error(format!("{what} worker failed: {error}")))?;

            let generation = self.workspace.generation_lock.read().await;
            let moved = self.workspace.generation_revision() != revision;
            drop(generation);
            newest = Some(result);
            if !moved {
                break;
            }
            tracing::debug!(
                request = what,
                attempt,
                "workspace generation moved under a read request, recomputing"
            );
        }
        Ok(newest.expect("the offload loop runs at least one pass"))
    }

    /// Whether `uri` still holds the exact snapshot a request started from.
    fn snapshot_is_current(&self, uri: &Url, snapshot: &Option<(Arc<String>, i32)>) -> bool {
        let Some((text, version)) = snapshot else {
            // Nothing was open when the request started; nothing to invalidate.
            return true;
        };
        self.workspace
            .documents
            .get_text_and_client_version(uri)
            .is_some_and(|(current_text, current_version)| {
                current_version == *version && Arc::ptr_eq(&current_text, text)
            })
    }

    async fn runnables(&self, params: RunnablesParams) -> Result<Vec<Runnable>> {
        let _generation = self.await_ready().await?;
        let file_path = params.text_document.uri.to_file_path().map_err(|()| {
            tower_lsp::jsonrpc::Error::invalid_params("runnables require a file URI")
        })?;
        if !file_path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
        {
            return Ok(Vec::new());
        }

        let project_root = self
            .workspace
            .project
            .read()
            .await
            .as_ref()
            .map(|project| project.root.clone());
        let cwd = project_root
            .clone()
            .or_else(|| file_path.parent().map(std::path::Path::to_path_buf))
            .ok_or_else(|| {
                tower_lsp::jsonrpc::Error::invalid_params("AL file has no parent directory")
            })?;
        let explorer = resolve_explorer_binary().map_err(internal_error)?;
        let discovered = al_analysis::queries::tests::discover_tests(&self.workspace)
            .map_err(|error| internal_error(error.to_string()))?;

        Ok(build_runnables(
            &params.text_document.uri,
            &file_path,
            &cwd,
            &explorer,
            project_root.is_some(),
            &discovered,
            params.position,
        ))
    }

    /// Recompute visible diagnostics after an atomic configuration change.
    ///
    /// Previous project publications are cleared under a short generation read
    /// lock, then open-file semantic work runs against versioned snapshots
    /// without blocking edits. Project scope finishes with a bridge-free native
    /// generation that merges only still-current semantic cache entries.
    /// A settings change such as `al.inlayHints.parameterNames` changes the
    /// hints of every open file, and the client keeps the hints it holds until
    /// it is asked to request them again. The request runs on its own task so
    /// the configuration handler does not wait for the client's answer.
    fn request_inlay_hint_refresh(&self) {
        if !self.inlay_hint_refresh.load(Ordering::Relaxed) {
            return;
        }
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(error) = client.inlay_hint_refresh().await {
                tracing::debug!(%error, "workspace/inlayHint/refresh failed");
            }
        });
    }

    async fn refresh_diagnostics_after_configuration(&self) {
        // The generation read lock and `diagnostic_publication` are held through
        // the clears, so a project pass cannot send between them.
        let generation = self.workspace.generation_lock.read().await;
        let mut publication = self.workspace.diagnostic_publication.lock().await;
        // The settings may change every list, so the next pass sends each one.
        publication.forget_all();
        let stale: Vec<Url> = {
            let mut published = self.workspace_diagnostic_uris.lock().await;
            published.drain().collect()
        };
        for uri in stale {
            let version = self.workspace.documents.get_client_version(&uri);
            self.client
                .publish_diagnostics(uri, Vec::new(), version)
                .await;
        }
        drop(publication);
        let open_snapshots: Vec<(Url, Arc<String>, i32)> = self
            .workspace
            .documents
            .open_uris()
            .into_iter()
            .filter_map(|uri| {
                self.workspace
                    .documents
                    .get_text_and_client_version(&uri)
                    .map(|(text, version)| (uri, text, version))
            })
            .collect();
        let scope = self.workspace.config.read().await.diagnostics_scope;
        drop(generation);

        for (uri, text, version) in open_snapshots {
            diagnostics::publish_diagnostics(self, &uri, text, version).await;
        }
        if scope == al_project::config::DiagnosticsScope::Project {
            diagnostics::publish_workspace_diagnostics(self).await;
        }
    }

    /// Only the delayed edit pass follows the trigger. A save or settings
    /// change must still reach the editor after switching to onSave.
    async fn cancel_pending_edits(&self) {
        let mut slot = self.project_semantic_task.lock().await;
        if let Some(task) = slot.take_if(|task| {
            task.pending.is_some() && matches!(task.pass, ProjectPass::Native | ProjectPass::Idle)
        }) {
            task.handle.abort();
        }
    }
}

/// Extract the "al" sub-object from a settings value, or use the value as-is.
///
/// Zed sends settings nested under an "al" key; other clients may send flat objects.
/// Used by both `initialize` and `did_change_configuration` to normalise the input.
/// The configuration a `didChangeConfiguration` starts from: the defaults,
/// then the `initializationOptions` settings. The caller merges the new
/// settings on top with `merge_reporting`.
fn staged_configuration(initial: &serde_json::Value) -> al_project::config::AlConfig {
    let mut config = al_project::config::AlConfig::default();
    if initial.is_object() {
        let _ = config.merge_reporting(initial);
    }
    config
}

fn extract_al_settings(value: serde_json::Value) -> serde_json::Value {
    value.get("al").cloned().unwrap_or(value)
}

/// What the trust gate read for this session's root.
///
/// Reading walks and hashes the project's analyzer folders, so it runs before
/// any guard is taken. [`SessionGate::apply`] reads nothing and runs under the
/// guard that installs the configuration.
struct SessionGate {
    /// The root, `inputs_fingerprint` and its probing part, taken before the
    /// files were read, so a write during the read shows up as a moved
    /// fingerprint.
    root: Option<(std::path::PathBuf, u64, u64)>,
    outcome: SessionGateOutcome,
}

enum SessionGateOutcome {
    /// No local project directory: there is no repository to ask.
    NoRoot,
    Read {
        reading: Box<al_project::trust::GateReading>,
        dotnet_advisory: Option<String>,
    },
    /// The repository's settings files could not be read.
    Unreadable(String),
}

impl SessionGate {
    fn read(root_uri: Option<&Url>) -> Self {
        let Some(root) = root_uri.and_then(|uri| uri.to_file_path().ok()) else {
            return Self {
                root: None,
                outcome: SessionGateOutcome::NoRoot,
            };
        };
        let probing = al_project::trust::probing_stamp(&root);
        let fingerprint = al_project::trust::combine_fingerprint(
            al_project::trust::settings_stamp(&root),
            probing,
        );
        let dotnet_advisory = al_project::trust::enforce_dotnet_path(&root).advisory;
        let outcome = match al_project::trust::read_gate(&root) {
            Ok(reading) => SessionGateOutcome::Read {
                reading: Box::new(reading),
                dotnet_advisory,
            },
            Err(error) => {
                tracing::warn!(%error, "cannot read this project's settings files for the trust check");
                SessionGateOutcome::Unreadable(error.to_string())
            }
        };
        Self {
            root: Some((root, fingerprint, probing)),
            outcome,
        }
    }

    /// [`SessionGate::read`] on a blocking thread.
    async fn read_off_runtime(root_uri: Option<Url>) -> Self {
        crate::server::cancel::spawn_blocking(move || Self::read(root_uri.as_ref()))
            .await
            .unwrap_or_else(|error| Self {
                root: None,
                outcome: SessionGateOutcome::Unreadable(format!(
                    "the trust check did not finish: {error}"
                )),
            })
    }

    /// Whether the trust inputs are as they were when this gate was read.
    ///
    /// The fingerprint walks the repository's probing paths, so it runs on the
    /// blocking pool. A failed worker counts as not current, which reads the
    /// gate again.
    async fn is_current(&self) -> bool {
        let Some((root, fingerprint, _)) = self.root.clone() else {
            return true;
        };
        match tokio::task::spawn_blocking(move || {
            al_project::trust::inputs_fingerprint(&root) == fingerprint
        })
        .await
        {
            Ok(current) => current,
            Err(error) => {
                tracing::warn!(%error, "trust inputs check worker failed");
                false
            }
        }
    }

    /// Record the fingerprint this gate was read at as the installed
    /// configuration's. Call under the configuration write guard that installs
    /// a configuration this gate was applied to.
    fn record(&self, cache: &crate::server::trust_cache::TrustCache) {
        if let Some((root, fingerprint, probing)) = &self.root {
            cache.record_gate(root, *fingerprint, *probing);
        }
    }

    /// Remove from `config` the privileged settings this project's own files
    /// ask for, unless the project is trusted, and return the message for the
    /// user.
    ///
    /// The editor merges `.zed/settings.json` from the worktree into the
    /// user's own settings before sending them, so what arrives here does not
    /// say where each value came from. The gate asks the repository files and
    /// takes back exactly what they contribute. With no root, or a root that
    /// is not a local file, there is no repository to ask, so every privileged
    /// value goes: the settings that arrived already carry whatever
    /// `.zed/settings.json` contributed, and nothing here can tell which ones
    /// those are. Containment answers the same situation the same way, with
    /// "No project is loaded, so no file path can be authorised".
    fn apply(&self, config: &mut al_project::config::AlConfig) -> Option<String> {
        match &self.outcome {
            SessionGateOutcome::NoRoot => {
                al_project::trust::deny_privileged(config);
                Some(
                    "AL settings that can run code were not applied: this session names no \
                     local project directory, so the settings a repository contributed cannot \
                     be told apart from your own."
                        .to_string(),
                )
            }
            SessionGateOutcome::Read {
                reading,
                dotnet_advisory,
            } => {
                reading.apply(config);
                match (reading.decision().advisory(), dotnet_advisory.clone()) {
                    (Some(settings), Some(dotnet)) => Some(format!("{settings}\n{dotnet}")),
                    (settings, dotnet) => settings.or(dotnet),
                }
            }
            SessionGateOutcome::Unreadable(error) => {
                // Unreadable repository settings cannot be subtracted one value
                // at a time, so every privileged field goes instead.
                al_project::trust::deny_privileged(config);
                Some(format!(
                    "AL settings that can run code were not applied: this project's settings \
                     files could not be read ({error})"
                ))
            }
        }
    }
}

impl AlServer {
    /// Gate the configuration again when anything the trust decision reads has
    /// changed since it was last gated.
    ///
    /// `initialize` and `didChangeConfiguration` gate the settings the editor
    /// sends, and a language server lives for the whole editor session in
    /// between. An `al-explorer trust --revoke`, or a commit that makes the
    /// record stale, reached the daemon on its next request and never reached
    /// this process, so its build command and semantic analysis kept loading
    /// what the user had withdrawn. When nothing moved this costs up to seven
    /// `stat` calls: the trust store, the user settings file, the two editor
    /// settings files, the two launch files, and the `dotnet` host when
    /// `AL_DOTNET_PATH` is set. The read of the settings files and the `stat`
    /// of each file under the probing paths the repository sets run again
    /// only after a watched file event or a configuration change, or once
    /// the last walk is `TRUST_RECHECK` (10 s) old. Gating only removes
    /// values, so trust granted mid-session takes effect at the next
    /// configuration change or restart.
    pub(crate) async fn refresh_trust(&self) {
        let root_uri = self.root_uri.read().await.clone();
        let Some(root) = root_uri.as_ref().and_then(|uri| uri.to_file_path().ok()) else {
            return;
        };
        // The fingerprint runs on the blocking pool. A failed worker counts as
        // changed, so the trust evaluation below runs.
        let cache = Arc::clone(&self.trust_cache);
        let unchanged = match crate::server::cancel::spawn_blocking(move || {
            cache.gated() == cache.fingerprint(&root)
        })
        .await
        {
            Ok(unchanged) => unchanged,
            Err(error) => {
                tracing::warn!(%error, "trust inputs check worker failed");
                false
            }
        };
        if unchanged {
            return;
        }
        // Read before the guard, so requests that read the configuration do
        // not wait on the hashing. Applying only removes values, so applying
        // this reading to a configuration installed in the meantime is sound.
        let gate = SessionGate::read_off_runtime(root_uri).await;
        let (advisory, package_paths_changed) = {
            let mut config = self.workspace.config.write().await;
            let before = (
                config.package_cache_path.clone(),
                config.app_local_folder_paths.clone(),
            );
            let advisory = gate.apply(&mut config);
            gate.record(&self.trust_cache);
            let package_paths_changed =
                before.0 != config.package_cache_path || before.1 != config.app_local_folder_paths;
            (advisory, package_paths_changed)
        };
        self.semantic_diagnostic_cache.lock().await.clear();
        self.session.transaction_cache.lock().await.clear();
        if let Some(advisory) = advisory {
            self.client
                .show_message(MessageType::WARNING, advisory)
                .await;
        }
        if package_paths_changed {
            self.reload_symbol_packages().await;
        }
    }

    /// The analyzer DLLs the bridge loads for `configured`, reused from the
    /// last pass while the configuration and the trust inputs fingerprint
    /// are the same and the entry is younger than `TRUST_RECHECK`. A miss
    /// searches on the blocking pool. Call after [`Self::refresh_trust`],
    /// which computes the fingerprint the entry is keyed on.
    pub(crate) async fn resolve_analyzers(
        &self,
        configured: Vec<String>,
        project_root: std::path::PathBuf,
        probing_paths: Vec<std::path::PathBuf>,
        toolchain: al_project::toolchain::AnalyzerPaths,
    ) -> std::result::Result<Vec<String>, String> {
        let key = crate::server::trust_cache::AnalyzerKey {
            configured: configured.clone(),
            project_root: project_root.clone(),
            probing_paths: probing_paths.clone(),
            toolchain: format!("{toolchain:?}"),
            fingerprint: self.trust_cache.current(),
        };
        if let Some(result) = self.trust_cache.analyzers(&key) {
            return result;
        }
        let resolved = crate::server::cancel::spawn_blocking(move || {
            diagnostics::resolve_semantic_analyzer_entries_reporting(
                &configured,
                &project_root,
                &probing_paths,
                &toolchain,
            )
        })
        .await;
        match resolved {
            Ok((result, read_repository)) => {
                self.trust_cache
                    .store_analyzers(key, result.clone(), read_repository);
                result
            }
            Err(error) => Err(format!("analyzer discovery worker failed: {error}")),
        }
    }

    /// Stage the project's symbol packages again from the current
    /// configuration, after a trust change took back a package folder. The
    /// project keeps `packages_dir` and `packages` until this runs, and the
    /// build and semantic analysis read them.
    async fn reload_symbol_packages(&self) {
        al_semantic::bridge::note_disk_change();
        match workspace::refresh_current_symbol_generation(&self.workspace, &self.init_controls)
            .await
        {
            Ok((loaded, symbols, failures)) => {
                tracing::info!(
                    loaded,
                    symbols,
                    "symbol packages staged again after a trust change"
                );
                workspace::show_package_load_failures(&self.client, &failures).await;
            }
            Err(error) => {
                tracing::warn!(%error, "symbol packages were not staged again after a trust change");
            }
        }
    }

    /// Read the trust gate again and apply it to `staged`, for an install that
    /// found the trust inputs moved since `gate` was read.
    async fn regate(
        &self,
        gate: &mut SessionGate,
        root_uri: &Option<Url>,
        staged: &mut al_project::config::AlConfig,
    ) {
        *gate = SessionGate::read_off_runtime(root_uri.clone()).await;
        if let Some(advisory) = gate.apply(staged) {
            self.client
                .show_message(MessageType::WARNING, advisory)
                .await;
        }
    }
}

/// Read the trust gate for `root_uri`, apply it to `config` and record it, for
/// a caller that installs `config` under the guard it already holds.
fn gate_repository_settings(
    root_uri: Option<&Url>,
    config: &mut al_project::config::AlConfig,
    cache: &crate::server::trust_cache::TrustCache,
) -> Option<String> {
    let gate = SessionGate::read(root_uri);
    let advisory = gate.apply(config);
    gate.record(cache);
    advisory
}

/// One running code action request in `code_action_cancels`.
struct CodeActionRun<'a> {
    cancels: &'a std::sync::Mutex<std::collections::HashMap<Url, al_project::cancel::CancelFlag>>,
    uri: Url,
    flag: al_project::cancel::CancelFlag,
}

impl Drop for CodeActionRun<'_> {
    fn drop(&mut self) {
        self.flag.cancel();
        let mut cancels = self
            .cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancels
            .get(&self.uri)
            .is_some_and(|newest| newest.same(&self.flag))
        {
            cancels.remove(&self.uri);
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for AlLsp {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let root_uri = params
            .root_uri
            .as_ref()
            .or_else(|| {
                params
                    .workspace_folders
                    .as_ref()
                    .and_then(|f| f.first().map(|wf| &wf.uri))
            })
            .cloned();

        tracing::info!(root_uri = ?root_uri, "initialize: storing root URI");

        // Never infer a common parent: it can contain unrelated apps. Path
        // order puts descendants immediately after their ancestor, so a
        // nested folder cannot double-count files or bypass scan exclusions.
        let mut folders: Vec<_> = params
            .workspace_folders
            .iter()
            .flatten()
            .filter_map(|folder| folder.uri.to_file_path().ok())
            .collect();
        let primary = root_uri.as_ref().and_then(|uri| uri.to_file_path().ok());
        // Decide before collapsing descendants. Discovery may select an app
        // above the outer folder, which would widen the single-root scan.
        if folders
            .iter()
            .any(|folder| Some(folder) != primary.as_ref())
        {
            folders.sort_unstable();
            folders.dedup_by(|next, previous| next.starts_with(previous.as_path()));
            let _ = self.init_controls.source_folders.set(folders.into());
        }
        *self.root_uri.write().await = root_uri;

        // Only emit `LocationLink[]` from go-to-definition when the client opted
        // in via `textDocument.definition.linkSupport`; otherwise the LSP spec
        // requires a plain `Location[]`.
        let link_support = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|td| td.definition.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false);
        self.definition_link_support
            .store(link_support, Ordering::Relaxed);

        let watched_files = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|watched| watched.dynamic_registration)
            .unwrap_or(false);
        self.watched_files_registration
            .store(watched_files, Ordering::Relaxed);

        // Only emit the nested `DocumentSymbol[]` outline when the client opted
        // in via `textDocument.documentSymbol.hierarchicalDocumentSymbolSupport`;
        // otherwise the LSP spec requires the flat `SymbolInformation[]` form.
        let hierarchical_symbols = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|td| td.document_symbol.as_ref())
            .and_then(|ds| ds.hierarchical_document_symbol_support)
            .unwrap_or(false);
        self.document_symbol_hierarchical
            .store(hierarchical_symbols, Ordering::Relaxed);
        let work_done_progress = params
            .capabilities
            .window
            .as_ref()
            .and_then(|window| window.work_done_progress)
            .unwrap_or(false);
        self.work_done_progress
            .store(work_done_progress, Ordering::Relaxed);
        let inlay_hint_refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.inlay_hint.as_ref())
            .and_then(|hints| hints.refresh_support)
            .unwrap_or(false);
        self.inlay_hint_refresh
            .store(inlay_hint_refresh, Ordering::Relaxed);
        let versioned_edits = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_edit.as_ref())
            .and_then(|edit| edit.document_changes)
            .unwrap_or(false);
        self.versioned_edits
            .store(versioned_edits, Ordering::Relaxed);

        if let Some(init_opts) = params.initialization_options {
            let al_settings = extract_al_settings(init_opts);
            *self.initial_al_settings.write().await = al_settings.clone();
            let root_uri = self.root_uri.read().await.clone();
            let (cap, advisory) = {
                let mut config = self.workspace.config.write().await;
                let report = config.merge_reporting(&al_settings);
                if !report.is_empty() {
                    tracing::warn!(
                        unknown = ?report.unknown_keys,
                        invalid = ?report.invalid_values,
                        "settings in initializationOptions were not applied"
                    );
                }
                let advisory =
                    gate_repository_settings(root_uri.as_ref(), &mut config, &self.trust_cache);
                al_symbols::index_pool::set_index_threads(config.index_threads);
                (config.max_document_size_bytes, advisory)
            };
            if let Some(advisory) = advisory {
                self.client
                    .show_message(MessageType::WARNING, advisory)
                    .await;
            }
            // apply the per-document size cap to the store.
            self.workspace.documents.set_max_doc_bytes(cap);
            tracing::info!("Parsed initialization options into config");
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        // INCREMENTAL: `did_change` applies ranged edits through
                        // `al_source::documents` with UTF-16 column handling, so
                        // there is no reason to make every keystroke re-send and
                        // re-ingest the whole document. A change notification
                        // without a range (full replacement) is still accepted by
                        // the same path, so clients that send full text keep
                        // working.
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        // Request save notifications so did_save can refresh diagnostics.
                        // `include_text: false` — we already have the latest text in the
                        // document store from did_change, so there's no need to re-send it.
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..Default::default()
                    },
                )),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".to_string(), ":".to_string()]),
                    ..Default::default()
                }),
                definition_provider: Some(OneOf::Left(true)),
                implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: SemanticTokensLegend {
                                token_types: al_syntax::tokens::token_types::LEGEND
                                    .iter()
                                    .map(|s| SemanticTokenType::new(s))
                                    .collect(),
                                token_modifiers: al_syntax::tokens::token_modifiers::LEGEND
                                    .iter()
                                    .map(|s| SemanticTokenModifier::new(s))
                                    .collect(),
                            },
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            range: None,
                            ..Default::default()
                        },
                    ),
                ),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(false),
                }),
                inlay_hint_provider: Some(OneOf::Left(true)),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    ..Default::default()
                }),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                // Push only. Every publish for a file carries its complete set
                // (native plus the latest compiler and analyzer findings). Zed
                // also pulls when a server offers it, on every edit, and each
                // pulled answer replaced the pushed set with a different subset,
                // so findings appeared and vanished. The pull handlers remain for
                // clients that call them regardless.
                diagnostic_provider: None,
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: SUPPORTED_COMMANDS.iter().map(|s| s.to_string()).collect(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "al-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        // guard against double-init when Zed sends `initialized` more than once
        // (e.g., when opening multiple worktrees or after a crash-restart cycle).
        if self
            .init_done
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            tracing::warn!("initialized: received duplicate `initialized` notification — ignoring");
            return;
        }

        self.client
            .log_message(MessageType::INFO, "AL Language Server initialized")
            .await;

        if let Some(warning) = crate::extension_build::startup_warning() {
            self.client
                .show_message(MessageType::WARNING, warning)
                .await;
        }

        let root_uri = self.root_uri.read().await.clone();
        tracing::info!(root_uri = ?root_uri, "initialized: spawning workspace init in background");

        // spawn workspace initialization into a background task so this
        // notification handler returns promptly. Clients must not be kept waiting by
        // NuGet downloads, package loading, or bridge initialization.
        let ws = Arc::clone(&self.workspace);
        let client = self.client.clone();
        let init_state = self.workspace_init_state.clone();
        let mut diagnostic_state = self.diagnostic_publication_state();
        let (start_pass, pass_may_start) = watch::channel(None);
        let start_pass = Arc::new(start_pass);
        let startup = self.startup_pass(Arc::clone(&start_pass));
        let (restored, restored_rx) = tokio::sync::oneshot::channel();
        diagnostic_state.startup = Some((Arc::clone(&startup), restored_rx));
        // Reserve the initial compiler pass before didOpen can race it.
        // Never block the notification on an already running analysis.
        let mut reserved = Arc::clone(&self.project_semantic_running)
            .try_lock_owned()
            .ok();
        let server = Arc::clone(&self.0);
        let handle = tokio::spawn(async move {
            // Publish Ready as soon as a complete pre-download generation
            // exists. A fatal pre-ready error is retained for every request.
            let init = async {
                let result = workspace::initialize_workspace(
                    ws,
                    client,
                    root_uri,
                    Some(init_state.clone()),
                    Some(diagnostic_state),
                    &server.init_controls,
                )
                .await;
                if let Err(error) = &result {
                    tracing::error!(%error, "workspace initialization failed");
                    if fail_startup(&init_state, error.to_string()) {
                        startup.discard_preview().await;
                    }
                }
                // An init that returned before it reset the semantic cache
                // (no project, a cancelled session) starts the pass here.
                start_pass.send_if_modified(|start| {
                    let unset = start.is_none();
                    if unset {
                        *start = Some(result.is_ok());
                    }
                    unset
                });
            };
            let server = &server;
            let mut restored = Some(restored);
            run_startup_diagnostics(init, pass_may_start, |initial| {
                let first = reserved.take();
                let startup = if initial { restored.take() } else { None };
                async move {
                    let _running = match first {
                        Some(guard) => guard,
                        None => {
                            Arc::clone(&server.project_semantic_running)
                                .lock_owned()
                                .await
                        }
                    };
                    if !server.session.is_cancelled() {
                        diagnostics::run_project_semantic_analysis(server, startup).await;
                    }
                }
            })
            .await;
        });
        *self.init_task.lock().await = Some(handle);

        // Without a watcher the index only learns about files the editor has
        // open, so a `git checkout` or a generator left every other file stale
        // until it was opened. The editor sends this server no JSON document,
        // so without one an edit to `app.json` or a debug configuration file
        // reached a symbol download only after `al.reindex`. The registration
        // is a request to the client. It runs on its own so `initialized` does
        // not wait on the reply.
        if self.watched_files_registration.load(Ordering::Relaxed) {
            let client = self.client.clone();
            tokio::spawn(async move {
                let options = DidChangeWatchedFilesRegistrationOptions {
                    watchers: WATCHED_FILE_GLOBS
                        .iter()
                        .map(|glob| FileSystemWatcher {
                            glob_pattern: GlobPattern::String((*glob).to_string()),
                            kind: None,
                        })
                        .collect(),
                };
                let registration = Registration {
                    id: "al-lsp-watched-files".to_string(),
                    method: "workspace/didChangeWatchedFiles".to_string(),
                    register_options: serde_json::to_value(options).ok(),
                };
                match client.register_capability(vec![registration]).await {
                    // From now on a request with no watched event since the
                    // last one lets the semantic runtime keep its file list.
                    Ok(()) => al_semantic::bridge::watch_disk_changes(),
                    Err(error) => tracing::warn!(%error, "could not register the file watchers"),
                }
            });
        }
    }

    /// Re-read `.al` files changed outside the editor. An open document is
    /// skipped: its editor text is newer than the disk. A change to the
    /// project's `app.json` or debug configuration reads those files into the
    /// loaded project again.
    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        // Keep the last event for each path, in notification order.
        let mut invalid_path = false;
        let mut seen = std::collections::HashSet::new();
        let mut events: Vec<_> = params
            .changes
            .iter()
            .rev()
            .filter_map(|event| {
                let Ok(path) = event.uri.to_file_path() else {
                    invalid_path = true;
                    return None;
                };
                seen.insert(path.clone())
                    .then_some((path, event.typ == FileChangeType::DELETED))
            })
            .collect();
        events.reverse();
        let batch = {
            let mut watched = self
                .watched
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watched.0 += 1;
            let number = watched.0;
            watched
                .1
                .extend(seen.into_iter().map(|path| (path, number)));
            WatchedBatch {
                server: Arc::clone(&self.0),
                number,
            }
        };
        // The semantic runtime lists the project folder again on its next
        // request.
        al_semantic::bridge::note_disk_change();
        // An editor save of an ordinary `.al` file does not touch the trust
        // inputs, so it keeps the probing stamp and the resolved analyzers.
        {
            // The project, or without one the editor's workspace folder.
            let project_root = self
                .workspace
                .project
                .read()
                .await
                .as_ref()
                .map(|project| project.root.clone());
            let root = match project_root {
                Some(root) => Some(root),
                None => self
                    .root_uri
                    .read()
                    .await
                    .as_ref()
                    .and_then(|uri| uri.to_file_path().ok()),
            };
            let probing = self
                .workspace
                .config
                .read()
                .await
                .assembly_probing_paths
                .clone();
            let trust = tokio::task::spawn_blocking(move || {
                let clear = invalid_path
                    || crate::server::trust_cache::events_change_trust(
                        root.as_deref(),
                        &probing,
                        events.iter().map(|(path, _)| path.as_path()),
                    );
                (events, clear)
            })
            .await;
            let Ok((paths, clear)) = trust else {
                self.trust_cache.clear();
                return;
            };
            events = paths;
            if clear {
                self.trust_cache.clear();
            }
        }
        match self.await_ready().await {
            Ok(generation) => drop(generation),
            Err(_) => {
                // The change may be the repair of what the first index build
                // failed on, such as too many files or a broken app.json.
                let failed = matches!(
                    *self.workspace_init_state.borrow(),
                    WorkspaceInitState::Failed(_)
                );
                if failed {
                    commands::reindex(&self.0).await;
                }
                return;
            }
        }
        let project_root = self
            .workspace
            .project
            .read()
            .await
            .as_ref()
            .map(|p| p.root.clone());
        let root_uri = self.root_uri.read().await.clone();
        if events.is_empty() {
            return;
        }
        // Files are read and parsed without the generation lock, so requests
        // go on meanwhile. The lock is held only to publish what was read.
        let staging = Arc::clone(&self.workspace);
        let started = std::time::Instant::now();
        let server = Arc::clone(&self.0);
        let number = batch.number;
        let batch_result = match tokio::task::spawn_blocking(move || {
            let workspace_root = watched_files::workspace_root(root_uri.as_ref());
            let mut manifest_batch = None;
            if let Some(root) = project_root.as_deref() {
                if params.changes.iter().any(|event| {
                    !event.uri.path().ends_with(".al") && is_project_file(root, &event.uri)
                }) {
                    manifest_batch = Some(server.init_controls.manifest_batches.subscribe());
                    let _publication = staging.generation_lock.blocking_write();
                    tokio::runtime::Handle::current().block_on(server.refresh_disk_manifest());
                }
            }
            let membership = watched_files::filter(
                &staging,
                project_root.as_deref(),
                workspace_root.as_deref(),
                server.init_controls.source_folders.get().map(AsRef::as_ref),
                &mut events,
            )?;
            membership.register_inferred(&server, number);
            let staged = al_workspace::stage_disk_changes(&staging, events);
            #[cfg(test)]
            if let Some(pause) = crate::server::cancel::test_pause::pause_for_workspace(&staging) {
                pause.note(staged.len());
                pause.wait();
            }
            Ok::<_, al_source::file_index::ScanError>((staged, membership, manifest_batch))
        })
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        format!("AL watched files could not be indexed: {error}"),
                    )
                    .await;
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "watched file worker failed");
                return;
            }
        };
        let (staged, mut membership, manifest_batch) = batch_result;
        let read_ms = started.elapsed().as_secs_f64() * 1000.0;
        // The worker itself holds the guard. Dropping an awaiting handler
        // must not expose half a batch while the worker finishes.
        let applied = tokio::task::spawn_blocking(move || {
            let _manifest_batch = manifest_batch;
            let server = &batch.server;
            let workspace = &server.workspace;
            let waited = std::time::Instant::now();
            let _generation = workspace.generation_lock.blocking_write();
            let lock_wait_ms = waited.elapsed().as_secs_f64() * 1000.0;
            let applying = std::time::Instant::now();
            let mut staged = staged;
            membership.discard_restored(&mut staged);
            let bounded = membership.bounded;
            let reindex = {
                let mut watched = server
                    .watched
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                membership.retain_current(&mut staged, workspace, &mut watched.1, batch.number)
            };
            // Rebuilding a URL from a path can lose the client's percent
            // encoding (e.g. Part%281%29.al). Compare paths under the same
            // generation lock so buffers opened during staging also win.
            let open_paths: std::collections::HashSet<_> = workspace
                .documents
                .open_uris()
                .into_iter()
                .filter_map(|uri| uri.to_file_path().ok())
                .collect();
            staged.retain(|change| !open_paths.contains(&change.path));
            if bounded {
                watched_files::check_publication(
                    workspace,
                    &mut staged,
                    server.init_controls.source_folders.get().map(AsRef::as_ref),
                )?;
            }
            // Even a confirmation can supersede a scan that saw a temporary
            // edit before the file returned to its indexed contents.
            let published = !staged.is_empty();
            let count = al_workspace::apply_staged_disk_changes(workspace, staged);
            if reindex {
                server
                    .init_controls
                    .rediscovery_pending
                    .store(true, Ordering::Release);
            }
            if published || reindex {
                server.init_controls.note_disk_publication();
            }
            let apply_ms = applying.elapsed().as_secs_f64() * 1000.0;
            drop(_generation);
            drop(_manifest_batch);
            // A started blocking worker outlives a cancelled notification.
            // Schedule rediscovery here so a committed removal always gets
            // its follow-up, even if the caller drops the join handle.
            let rediscovery = reindex.then(|| {
                let server = Arc::clone(server);
                tokio::spawn(async move {
                    if !server.session.is_cancelled() {
                        commands::reindex(&server).await;
                    }
                })
            });
            Ok::<_, al_source::file_index::ScanError>((count, rediscovery, lock_wait_ms, apply_ms))
        })
        .await;
        let (count, rediscovery, lock_wait_ms, apply_ms) = match applied {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        format!("AL watched files could not be indexed: {error}"),
                    )
                    .await;
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "watched file worker failed");
                return;
            }
        };
        tracing::debug!(
            files = count,
            read_ms,
            lock_wait_ms,
            apply_ms,
            "watched files staged and published"
        );
        if let Some(task) = rediscovery {
            if let Err(error) = task.await {
                tracing::warn!(%error, "could not schedule project rediscovery");
            }
            return;
        }
        if count == 0 {
            return;
        }
        tracing::info!(files = count, "files changed on disk");
        let scope = self.workspace.config.read().await.diagnostics_scope;
        workspace::warn_incomplete_index(&self.workspace, &self.client, &self.init_controls).await;
        if scope == al_project::config::DiagnosticsScope::Project {
            self.queue_project_check(PROJECT_SAVE_DEBOUNCE, ProjectChange::Disk)
                .await;
        }
    }

    async fn shutdown(&self) -> Result<()> {
        // Close the logical session before aborting task handles. This is the
        // fail-closed guard for a task that is already running or whose handle
        // races with shutdown: it may finish local computation, but it cannot
        // write to tower-lsp's transport after `exit` closes that transport.
        self.session.cancel();
        self.workspace_init_state
            .send_replace(WorkspaceInitState::Failed(
                "language server is shutting down".to_string(),
            ));
        // Each handle is taken out of its slot before it is awaited. A guard
        // in the `for` or `if let` head would otherwise stay held until the
        // aborted task has finished.
        let pending_diagnostics: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self.diag_tasks.lock().await;
            guard.drain().map(|(_, task)| task).collect()
        };
        let pending_transactions: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self.transaction_tasks.lock().await;
            guard.drain().map(|(_, task)| task).collect()
        };
        let project_semantic = self
            .project_semantic_task
            .lock()
            .await
            .take()
            .map(|check| check.handle);
        for task in pending_diagnostics
            .into_iter()
            .chain(pending_transactions)
            .chain(project_semantic)
        {
            task.abort();
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    return Err(internal_error(format!(
                        "diagnostics task failed during shutdown: {error}"
                    )));
                }
            }
        }
        let init_task = self.init_task.lock().await.take();
        if let Some(task) = init_task {
            task.abort();
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    return Err(internal_error(format!(
                        "workspace initialization task failed during shutdown: {error}"
                    )));
                }
            }
        }
        let reindex_task = self.reindex_task.lock().await.take();
        if let Some(task) = reindex_task {
            task.abort();
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    return Err(internal_error(format!(
                        "workspace reindex task failed during shutdown: {error}"
                    )));
                }
            }
        }
        crate::semantic::shutdown_bridge(&self.workspace).await;
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let generation = self.workspace.generation_lock.write().await;
        let uri = params.text_document.uri.clone();
        let client_version = params.text_document.version;
        tracing::debug!(uri = %uri, len = params.text_document.text.len(), "did_open");

        if let Err(error) = self.workspace.documents.open_with_client_version(
            uri.clone(),
            params.text_document.text,
            client_version,
        ) {
            drop(generation);
            tracing::error!(uri = %uri, %error, "did_open rejected document");
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("AL language server could not open {uri}: {error}"),
                )
                .await;
            let mut publication = self.workspace.diagnostic_publication.lock().await;
            publication.forget(uri.as_str());
            self.client
                .publish_diagnostics(uri, Vec::new(), Some(client_version))
                .await;
            drop(publication);
            return;
        }
        let superseded_close = self.restores.supersede(&uri);
        // The file's last Microsoft diagnostics stay until the pass this open
        // starts replaces them, so they do not blink out on open.
        if let Some((text, version)) = self.workspace.documents.get_text_and_client_version(&uri) {
            // A saved tab normally has an exact parse in the file index.
            // The disk can change before the watcher batch reaches us, and
            // a client may also restore an unsaved buffer on first open.
            let index = &self.workspace.file_index;
            let path = uri
                .to_file_path()
                .ok()
                .filter(|path| !al_workspace::is_virtual_package_file(path));
            let exact = path.as_deref().filter(|path| index.holds_text(path, &text));
            let reused = exact.is_some_and(|path| {
                al_workspace::reuse_indexed_parse(&self.workspace, index, &uri, path)
            });
            let changed = path
                .as_deref()
                .filter(|path| exact.is_none() && !index.holds_editor_lines(path, &text));
            if let Some(path) = changed {
                diagnostics::remap_opening_tab(self, &uri, path, &text).await;
            }
            // Restoring a dirty tab can be the only notification for a
            // changed declaration. Before Ready the startup pass already
            // reads that buffer. A missing cached tree alone is not an edit.
            let project = if changed.is_some()
                && matches!(
                    *self.workspace_init_state.borrow(),
                    WorkspaceInitState::Ready
                )
                && is_project_source(&uri)
            {
                let config = self.workspace.config.read().await;
                project_edit(&config, &uri, al_syntax::parser::EditScope::Declarations)
            } else {
                None
            };
            {
                let mut opened = self
                    .opened_unlike_index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // A superseded close can leave a matching unsaved overlay in
                // the index. It is not evidence of the last saved content.
                if changed.is_none() && !superseded_close {
                    opened.remove(&uri);
                } else {
                    opened.insert(uri.clone());
                }
            }
            if reused {
                self.workspace.mark_generation_changed();
            } else {
                al_workspace::on_document_change(&self.workspace, &uri, &text);
            }
            // tower-lsp has four request slots. Holding one through each
            // compiler pass delays the fifth open (and unrelated commands).
            // Register before releasing the generation so a following edit
            // or close can always cancel this exact snapshot.
            self.queue_diagnostics(uri, Some((text, version, diagnostics::FileTrigger::Open)))
                .await;
            if let Some(change) = project {
                self.queue_project_check(PROJECT_SAVE_DEBOUNCE, change)
                    .await;
            }
            drop(generation);
        } else {
            drop(generation);
            tracing::error!(uri = %uri, "did_open document disappeared before diagnostics snapshot");
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!(
                        "AL language server opened {uri}, but its document state disappeared before analysis"
                    ),
                )
                .await;
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let generation = self.workspace.generation_lock.write().await;
        let uri = params.text_document.uri.clone();
        let client_version = params.text_document.version;
        tracing::debug!(uri = %uri, version = client_version, change_count = params.content_changes.len(), "did_change");

        let changes: Vec<al_source::documents::TextChange> = params
            .content_changes
            .iter()
            .map(|c| al_source::documents::TextChange {
                range: c.range.map(|r| al_source::documents::TextRange {
                    start_line: r.start.line,
                    start_character: r.start.character,
                    end_line: r.end.line,
                    end_character: r.end.character,
                }),
                text: c.text.clone(),
            })
            .collect();
        // apply the changes and capture the resulting text under a
        // single write lock. A separate `apply_changes` + `get_text` pair would
        // leave a TOCTOU window where a concurrent `did_change` (tower-lsp can
        // interleave handlers under load) applies a later keystroke between the
        // mutation and the read, feeding a version-skewed snapshot into the
        // debounced diagnostics task.
        let previous = al_workspace::PreviousParse::capture(&self.workspace, &uri);
        match self.workspace.documents.apply_versioned_changes_and_get(
            &uri,
            client_version,
            &changes,
        ) {
            Ok((text_arc, _version)) => {
                // A rejected batch must never move the displayed ranges.
                if let Some(cached) = self.session.transaction_cache.lock().await.get_mut(&uri) {
                    cached.remap(&params.content_changes);
                }
                // `on_document_edit` reparses the document, clones its text
                // and rebuilds this file's index entries. On a 10k-line AL file
                // that is milliseconds of CPU per keystroke, and running it
                // here occupied the tokio worker that also drives every other
                // connection's futures. The generation write guard still spans
                // the whole mutation, so the document store and the file index
                // stay in step; only the CPU moves to the blocking pool.
                let reindex_workspace = Arc::clone(&self.workspace);
                let reindex_uri = uri.clone();
                let reindex_text = Arc::clone(&text_arc);
                let compiler_cache = Arc::clone(&self.semantic_diagnostic_cache);
                let edit_scope = match tokio::task::spawn_blocking(move || {
                    let edit = al_workspace::on_document_edit(
                        &reindex_workspace,
                        &reindex_uri,
                        &reindex_text,
                        previous,
                    );
                    // Move surviving findings once per accepted edit, even if
                    // the next key cancels this version's diagnostic pass.
                    if let Some((old, span)) = edit.replacement {
                        if let Some(cached) = compiler_cache.blocking_lock().get_mut(&reindex_uri) {
                            cached.remap(&old, &reindex_text, span);
                        }
                    }
                    edit.scope
                })
                .await
                {
                    Ok(scope) => scope,
                    Err(error) => {
                        // The index is now behind the document store. Say so
                        // rather than serving stale results silently.
                        tracing::error!(uri = %uri, %error, "did_change: re-index worker failed");
                        drop(generation);
                        self.client
                            .show_message(
                                MessageType::ERROR,
                                format!(
                                    "AL language server could not re-index {uri} after an edit. \
                                 Run al.reindex to resynchronize."
                                ),
                            )
                            .await;
                        return;
                    }
                };
                // Only schedule per-keystroke diagnostics when trigger is Continuous.
                // In OnSave mode, diagnostics are deferred to did_save to avoid per-keystroke work.
                let (trigger, project) = {
                    let config = self.workspace.config.read().await;
                    (
                        config.diagnostics_trigger,
                        project_edit(&config, &uri, edit_scope),
                    )
                };
                // A compiler applying results under a generation read lock
                // must also see the replacement pass for this declaration.
                if let Some(change) = project {
                    let delay = match change {
                        ProjectChange::Edit { compiler: false } => WORKSPACE_DIAGNOSTICS_DEBOUNCE,
                        _ => PROJECT_EDIT_DEBOUNCE,
                    };
                    self.queue_project_check(delay, change).await;
                }
                drop(generation);
                if trigger == al_project::config::DiagnosticsTrigger::Continuous {
                    self.schedule_diagnostics(uri).await;
                } else {
                    // Cancel any lingering debounced task for THIS document from
                    // a previous Continuous session. Other documents' pending
                    // runs are untouched.
                    if let Some(old) = self.diag_tasks.lock().await.remove(&uri) {
                        old.abort();
                    }
                    self.cancel_pending_edits().await;
                }
            }
            Err(error) => {
                drop(generation);
                tracing::error!(uri = %uri, client_version, %error, "did_change rejected batch");
                let message_type = if matches!(
                    error,
                    al_source::documents::DocumentMutationError::StaleClientVersion { .. }
                ) {
                    MessageType::WARNING
                } else {
                    MessageType::ERROR
                };
                self.client
                    .show_message(
                        message_type,
                        format!(
                            "AL language server rejected an edit for {uri}: {error}. Reopen the file if editor and server content are no longer synchronized."
                        ),
                    )
                    .await;
            }
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        tracing::debug!(uri = %uri, "did_close");
        let generation = self.workspace.generation_lock.write().await;
        // The buffer as the last project pass could have read it. Version 0
        // means no edit arrived after didOpen.
        let closed_text = self.workspace.documents.get_text_and_version(&uri);
        let opened_unlike_index = self
            .opened_unlike_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uri);
        let Some((closed_text, closed_version)) = closed_text else {
            drop(generation);
            tracing::warn!(uri = %uri, "did_close received for a document that is not open");
            self.client
                .show_message(
                    MessageType::WARNING,
                    format!(
                        "AL language server received a close for a document that is not open: {uri}"
                    ),
                )
                .await;
            return;
        };
        // Mark the handoff before removing the versioned buffer. A worker
        // already running on another thread must never treat it as disk text.
        let restore = uri
            .to_file_path()
            .ok()
            .filter(|path| !al_workspace::is_virtual_package_file(path))
            .map(|path| (path, self.restores.begin(&uri)));
        self.workspace.documents.close(&uri);
        // In project scope a closed file keeps its Microsoft diagnostics, as
        // in the Problems list of VS Code. In document scope it shows none.
        if self.workspace.config.read().await.diagnostics_scope
            != al_project::config::DiagnosticsScope::Project
        {
            self.semantic_diagnostic_cache.lock().await.remove(&uri);
        }
        self.session.transaction_cache.lock().await.remove(&uri);
        if let Some(task) = self.transaction_tasks.lock().await.remove(&uri) {
            task.abort();
        }
        if let Some(flag) = self
            .code_action_cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uri)
        {
            flag.cancel();
        }

        // Cancel this document's pending debounced diagnostics task. Without
        // this, a task armed by the last keystroke can wake after the close and
        // publish ghost squiggles. The in-task `contains` check is the primary
        // guard; aborting here also prevents unnecessary work. Other documents
        // keep their pending runs.
        if let Some(old) = self.diag_tasks.lock().await.remove(&uri) {
            old.abort();
        }

        if let Some((path, restore)) = restore {
            // The buffer is gone, but a matching disk source still owns the
            // same parse, declarations and call graph. Preserve them until we
            // know the index must actually change.
            self.workspace.mark_generation_changed();
            drop(generation);
            let root_uri = self.root_uri.read().await.clone();
            let (generation, disk_source) = loop {
                let root_uri = root_uri.clone();
                let read_path = path.clone();
                let folders = self.init_controls.source_folders.get().cloned();
                let workspace = Arc::clone(&self.workspace);
                let staged = tokio::task::spawn_blocking(move || {
                    let root = watched_files::workspace_root(root_uri.as_ref());
                    let project = workspace
                        .project
                        .blocking_read()
                        .as_ref()
                        .map(|p| p.root.clone());
                    let included = watched_files::restore_in_scope(
                        project.as_deref(),
                        root.as_deref(),
                        folders.as_deref(),
                        &read_path,
                    );
                    al_workspace::StagedDiskChange::read(&workspace, read_path, !included)
                })
                .await;
                let generation = self.workspace.generation_lock.write().await;
                if !restore.is_current() || self.workspace.documents.contains(&uri) {
                    // Even a second close may already have completed.
                    tracing::debug!(uri = %uri, "did_close restore superseded by a later did_open");
                    return;
                }
                if staged
                    .as_ref()
                    .is_ok_and(|read| !read.is_current(&self.workspace))
                {
                    // A watcher or a reindex replaced this entry during I/O.
                    // Retry off the lock, including when the first read failed.
                    continue;
                }
                break (generation, staged);
            };

            let error_message = match disk_source {
                Ok(mut staged) => {
                    // A larger saved file can exceed the shared budget even
                    // when the discarded buffer fitted at the last scan.
                    let budget = if let Some(folders) = self.init_controls.source_folders.get() {
                        watched_files::check_publication(
                            &self.workspace,
                            std::slice::from_mut(&mut staged),
                            Some(folders),
                        )
                    } else {
                        Ok(())
                    };
                    if let Err(error) = budget {
                        al_workspace::on_document_close(&self.workspace, &uri);
                        self.workspace.file_index.record_unread_file(&path, &error);
                        Some(format!(
                            "Closed AL document exceeds workspace source limits: {error}"
                        ))
                    } else {
                        staged.restore_closed(&self.workspace, &uri).err().map(|error| {
                            tracing::error!(%error, "closed AL document could not be restored from disk");
                            format!("Closed AL document was removed from the index because its saved source could not be read: {error}")
                        })
                    }
                }
                Err(error) => {
                    al_workspace::on_document_close(&self.workspace, &uri);
                    self.workspace.file_index.remove_file(&path);
                    tracing::error!(%error, "closed-document restore worker failed");
                    Some(format!(
                        "Closed AL document was removed from the index because its restore worker failed: {error}"
                    ))
                }
            };
            // A save followed by a close no longer has an open overlay to
            // protect the restored disk text at full-index publication.
            self.init_controls.note_disk_publication();
            let unchanged = closed_version == 0
                && self
                    .workspace
                    .file_index
                    .holds_editor_lines(&path, &closed_text);
            drop(restore);
            // An unchanged saved file still belongs in the project's Problems
            // list. Avoid clearing it between the open and closed reports.
            // Discard a transient buffer's compiler findings before the
            // native pass can merge them back into the restored disk text.
            let scope = self.workspace.config.read().await.diagnostics_scope;
            if !unchanged || scope != al_project::config::DiagnosticsScope::Project {
                self.semantic_diagnostic_cache.lock().await.remove(&uri);
                diagnostics::publish_clear(&self.workspace, &self.client, uri.clone()).await;
            }
            if scope == al_project::config::DiagnosticsScope::Project
                && (!unchanged || opened_unlike_index)
            {
                // Reverting to disk can also change another file's errors.
                self.schedule_project_semantic(PROJECT_SAVE_DEBOUNCE).await;
            }
            drop(generation);
            if let Some(message) = error_message {
                self.client.show_message(MessageType::ERROR, message).await;
            }
            if scope == al_project::config::DiagnosticsScope::Project {
                diagnostics::publish_workspace_diagnostics(self).await;
            }
        } else {
            al_workspace::on_document_close(&self.workspace, &uri);
            drop(generation);
            diagnostics::publish_clear(&self.workspace, &self.client, uri).await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        tracing::debug!(uri = %uri, "did_save");
        // The save publishes below, so a pending debounced pass for the same
        // file would analyse it a second time.
        if let Some(pending) = self.diag_tasks.lock().await.remove(&uri) {
            pending.abort();
        }

        // A save can arrive directly behind didChange. Read the version
        // after the edit publishes and release the generation before any
        // compiler work or notification to the editor.
        let (document, project, batch) = {
            let _generation = self.workspace.generation_lock.read().await;
            let config = self.workspace.config.read().await;
            (
                self.workspace.documents.get_text_and_client_version(&uri),
                config.diagnostics_scope == al_project::config::DiagnosticsScope::Project,
                diagnostics::project_analysis_enabled(&config),
            )
        };
        if let Some((text, version)) = document {
            if batch && is_project_source(&uri) {
                // Record the save before starting local lint. A slow rule
                // in just one file must not split Save All into two passes.
                self.queue_project_check(
                    PROJECT_SAVE_DEBOUNCE,
                    ProjectChange::Save(uri.clone(), Arc::clone(&text), version),
                )
                .await;
                // Waiting here for lint would occupy a transport request
                // slot and block the remaining files in a large Save All.
                self.queue_diagnostics(
                    uri,
                    Some((text, version, diagnostics::FileTrigger::ProjectSave)),
                )
                .await;
                return;
            }
            diagnostics::publish_diagnostics(self, &uri, text, version).await;
        } else {
            tracing::warn!(uri = %uri, "did_save: document not in store, skipping diagnostics");
        }
        if project {
            self.queue_project_check(PROJECT_SAVE_DEBOUNCE, ProjectChange::Disk)
                .await;
        }
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        tracing::info!("did_change_configuration");
        match self.await_ready().await {
            Ok(generation) => drop(generation),
            Err(error) => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        format!("AL configuration was not applied: {}", error.message),
                    )
                    .await;
                return;
            }
        }

        // A changed setting can name other analyzers or probing paths.
        self.trust_cache.clear();
        let al_settings = extract_al_settings(params.settings);
        let (old_cache_path, old_local_paths) = {
            let current = self.workspace.config.read().await;
            (
                current.package_cache_path.clone(),
                current.app_local_folder_paths.clone(),
            )
        };
        let mut staged_config = staged_configuration(&*self.initial_al_settings.read().await);
        let report = staged_config.merge_reporting(&al_settings);
        let root_uri = self.root_uri.read().await.clone();
        // Every install below checks that the trust inputs have not moved
        // since this reading, and gates the copy again when they have, so a
        // revoke that lands while this handler waits is not undone.
        let mut gate = SessionGate::read_off_runtime(root_uri.clone()).await;
        if let Some(advisory) = gate.apply(&mut staged_config) {
            self.client
                .show_message(MessageType::WARNING, advisory)
                .await;
        }
        let symbol_paths_changed = |config: &al_project::config::AlConfig| {
            old_cache_path != config.package_cache_path
                || old_local_paths != config.app_local_folder_paths
        };
        if !report.unknown_keys.is_empty() {
            tracing::warn!(
                keys = ?report.unknown_keys,
                "ignoring AL settings this server does not model"
            );
        }
        if !report.invalid_values.is_empty() {
            let msg = format!("Invalid AL settings: {}", report.invalid_values.join(", "));
            self.client.show_message(MessageType::WARNING, &msg).await;
        }
        if let Err(error) = self
            .workspace
            .documents
            .validate_max_doc_bytes(staged_config.max_document_size_bytes)
        {
            tracing::error!(%error, "configuration would invalidate an open document");
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!(
                        "AL configuration was not applied because maxDocumentSizeBytes would invalidate an open document: {error}"
                    ),
                )
                .await;
            return;
        }

        if !symbol_paths_changed(&staged_config) {
            let publication = loop {
                let publication = self.workspace.generation_lock.write().await;
                // Checked under the write guard, so a revoke that landed while
                // this waited for the guard is seen.
                if gate.is_current().await {
                    break Some(publication);
                }
                drop(publication);
                self.regate(&mut gate, &root_uri, &mut staged_config).await;
                // A revoke can take back a repository package path, and the
                // packages are then staged again below.
                if symbol_paths_changed(&staged_config) {
                    break None;
                }
            };
            if let Some(publication) = publication {
                let (same_inputs, trigger_changed) = {
                    let mut config = self.workspace.config.write().await;
                    gate.record(&self.trust_cache);
                    // A trigger change affects scheduling only. Compare the
                    // parsed inputs once, after installing the new trigger.
                    let trigger_changed =
                        config.diagnostics_trigger != staged_config.diagnostics_trigger;
                    config.diagnostics_trigger = staged_config.diagnostics_trigger;
                    let same_inputs = same_settings(&config, &staged_config);
                    if !same_inputs {
                        *config = staged_config.clone();
                    }
                    (same_inputs, trigger_changed)
                };
                if same_inputs {
                    drop(publication);
                    if !trigger_changed {
                        tracing::info!("Configuration unchanged");
                    } else if staged_config.diagnostics_scope
                        == al_project::config::DiagnosticsScope::Project
                    {
                        // Include unsaved edits, leaving the old reports on
                        // screen until each replacement is ready.
                        self.schedule_project_semantic(PROJECT_SEMANTIC_DEBOUNCE)
                            .await;
                    } else if staged_config.diagnostics_trigger
                        == al_project::config::DiagnosticsTrigger::Continuous
                    {
                        for uri in self.workspace.documents.open_uris() {
                            self.schedule_diagnostics(uri).await;
                        }
                    }
                    return;
                }
                self.workspace
                    .documents
                    .set_max_doc_bytes(staged_config.max_document_size_bytes);
                al_symbols::index_pool::set_index_threads(staged_config.index_threads);
                self.semantic_diagnostic_cache.lock().await.clear();
                self.workspace.mark_generation_changed();
                drop(publication);
                tracing::info!("Configuration updated");
                self.refresh_diagnostics_after_configuration().await;
                self.request_inlay_hint_refresh();
                self.schedule_project_semantic(PROJECT_SEMANTIC_DEBOUNCE)
                    .await;
                return;
            }
        }

        loop {
            let generation = self.workspace.generation_lock.read().await;
            // Keyed on the package revision: staging re-reads every `.app` in
            // the cache, and a retry keyed on `generation_revision` restarted
            // on every keystroke and never published the new settings.
            let revision = self.workspace.package_revision();
            let project = self.workspace.project.read().await.clone();

            let Some(mut project) = project else {
                drop(generation);
                let publication = self.workspace.generation_lock.write().await;
                if self.workspace.package_revision() != revision {
                    drop(publication);
                    continue;
                }
                // Checked under the write guard, as above.
                if !gate.is_current().await {
                    drop(publication);
                    self.regate(&mut gate, &root_uri, &mut staged_config).await;
                    continue;
                }
                {
                    let mut config = self.workspace.config.write().await;
                    gate.record(&self.trust_cache);
                    *config = staged_config.clone();
                }
                self.workspace.mark_generation_changed();
                self.semantic_diagnostic_cache.lock().await.clear();
                drop(publication);
                self.workspace
                    .documents
                    .set_max_doc_bytes(staged_config.max_document_size_bytes);
                al_symbols::index_pool::set_index_threads(staged_config.index_threads);
                tracing::info!("Configuration updated (no active AL project)");
                self.refresh_diagnostics_after_configuration().await;
                self.request_inlay_hint_refresh();
                self.schedule_project_semantic(PROJECT_SEMANTIC_DEBOUNCE)
                    .await;
                return;
            };

            let worker_config = staged_config.clone();
            // Package parsing is staged optimistically. Release the live
            // generation before blocking work, then publish only if its
            // revision is still current.
            drop(generation);
            let staged = tokio::task::spawn_blocking(move || {
                project
                    .apply_symbol_settings(&worker_config)
                    .map_err(|error| error.to_string())?;
                let files = workspace::package_files(&project.packages);
                let attempted = project.packages.len();
                let symbols = al_symbols::SymbolIndex::new();
                let cache = al_symbols::cache::SymbolCache::default_location();
                let loaded = symbols
                    .load_packages_cached(&project.packages, &cache)
                    .map_err(|error| error.to_string())?;
                symbols.load_runtime_enums();
                Ok::<_, String>((project, symbols, loaded, attempted, files))
            })
            .await;

            let (mut project, symbols, loaded, attempted, files) = match staged {
                Ok(Ok(staged)) => staged,
                Ok(Err(error)) => {
                    tracing::error!(%error, "configured symbol package generation rejected");
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            format!(
                                "Failed to apply AL symbol package settings; the previous configuration and complete generation remain active: {error}"
                            ),
                        )
                        .await;
                    return;
                }
                Err(error) => {
                    tracing::error!(%error, "symbol package reload worker failed");
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            format!(
                                "Failed to apply AL symbol package settings because the reload worker failed: {error}"
                            ),
                        )
                        .await;
                    return;
                }
            };

            let publication = self.workspace.generation_lock.write().await;
            if self.workspace.package_revision() != revision {
                drop(publication);
                continue;
            }
            // Checked under the write guard, as above.
            if !gate.is_current().await {
                // The packages were staged from a copy gated before the trust
                // inputs moved, so they are staged again from the new gate.
                drop(publication);
                self.regate(&mut gate, &root_uri, &mut staged_config).await;
                continue;
            }

            // Both guards are taken before the first swap, so the publication
            // sequence below has no await point that a cancelled handler could
            // unwind from with the indexes and the project disagreeing. The
            // order is project, then config: a task that holds a config guard
            // while it waits for the project deadlocks against this one.
            let mut published_project = self.workspace.project.write().await;
            let mut published_config = self.workspace.config.write().await;
            workspace::keep_published_project_files(&mut project, published_project.as_ref());
            self.workspace.symbols.replace_with(&symbols);
            *published_project = Some(project);
            gate.record(&self.trust_cache);
            *published_config = staged_config.clone();
            // This load is all or nothing, so no package failed.
            self.workspace.replace_package_info(
                loaded.iter().map(al_workspace::PackageInfo::from).collect(),
                Vec::new(),
            );
            self.workspace.invalidate_insight_graph();
            self.workspace.mark_package_generation_changed();
            self.init_controls
                .record_primary_packages(&self.workspace, files);
            self.workspace.mark_generation_changed();
            drop(published_config);
            drop(published_project);
            self.semantic_diagnostic_cache.lock().await.clear();
            let symbol_count = self.workspace.symbols.len();
            drop(publication);

            self.workspace
                .documents
                .set_max_doc_bytes(staged_config.max_document_size_bytes);
            al_symbols::index_pool::set_index_threads(staged_config.index_threads);
            tracing::info!(
                attempted,
                loaded = loaded.len(),
                symbols = symbol_count,
                "Configuration and symbol generation updated"
            );
            self.refresh_diagnostics_after_configuration().await;
            self.request_inlay_hint_refresh();
            self.schedule_project_semantic(PROJECT_SEMANTIC_DEBOUNCE)
                .await;
            return;
        }
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        // The generation read guard is released here, before the awaited bridge
        // calls below, so a concurrent edit is never queued behind this request.
        let snapshot = self.snapshot_after_ready(uri).await?;
        let revision = self.workspace.package_revision();
        let Some(view) = self.document_workspace(uri).await? else {
            return Ok(None);
        };
        let start = std::time::Instant::now();
        let result = hover::handle_hover(&view, uri, position)
            .await
            .map_err(internal_error)?;
        if revision != self.workspace.package_revision()
            || !self.snapshot_is_current(uri, &snapshot)
        {
            tracing::debug!(uri = %uri, "hover: document changed during analysis, discarding stale result");
            return Ok(None);
        }
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri, line = position.line, col = position.character, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "hover");
        Ok(result)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        // Declarations and local arguments can use the buffer and the
        // compiler catalog while packages are still being indexed. Never
        // offer a partial list of workspace objects from that generation.
        if let Some(snapshot) = self.startup_snapshot(uri).await {
            if let Some(entries) = al_analysis::queries::completions::completions_before_index(
                &self.workspace,
                uri,
                &snapshot.0,
                position.into(),
            )
            .map_err(|error| internal_error(error.to_string()))?
            {
                let result = completions::response(Some(&snapshot.0), position, entries);
                if !self.snapshot_is_current(uri, &Some(snapshot)) {
                    return Ok(None);
                }
                return Ok(result);
            }
        }
        // See `snapshot_after_ready`: the guard must not span the bridge await.
        let snapshot = self.snapshot_after_ready(uri).await?;
        let revision = self.workspace.package_revision();
        let Some(view) = self.document_workspace(uri).await? else {
            return Ok(None);
        };
        let start = std::time::Instant::now();
        let result = completions::handle_completion(&view, uri, position)
            .await
            .map_err(internal_error)?;
        if revision != self.workspace.package_revision()
            || !self.snapshot_is_current(uri, &snapshot)
        {
            tracing::debug!(uri = %uri, "completion: document changed during analysis, discarding stale result");
            return Ok(None);
        }
        let elapsed = start.elapsed();
        let count = result
            .as_ref()
            .map(|r| match r {
                CompletionResponse::Array(v) => v.len(),
                CompletionResponse::List(l) => l.items.len(),
            })
            .unwrap_or(0);
        tracing::debug!(uri = %uri, line = position.line, col = position.character, count, elapsed_us = elapsed.as_micros() as u64, "completion");
        Ok(result)
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let snapshot = self.snapshot_after_ready(uri).await?;
        let revision = self.workspace.package_revision();
        let Some(view) = self.document_workspace(uri).await? else {
            return Ok(None);
        };
        let _generation = self.await_indexed(Some(uri)).await?;
        if revision != self.workspace.package_revision()
            || !self.snapshot_is_current(uri, &snapshot)
        {
            return Ok(None);
        }
        let position = params.text_document_position_params.position;
        let start = std::time::Instant::now();
        let result =
            definition::handle_definition(self, &view, uri, position).map_err(internal_error)?;
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri, line = position.line, col = position.character, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "goto_definition");
        Ok(result)
    }

    async fn goto_implementation(
        &self,
        params: GotoImplementationParams,
    ) -> Result<Option<GotoImplementationResponse>> {
        let uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let position = params.text_document_position_params.position;
        let workspace = Arc::clone(&self.workspace);
        let locations = self
            .offload_after_ready("go-to-implementation", ReadScope::Workspace, move || {
                al_analysis::queries::implementation::find_implementations(
                    &workspace,
                    &uri,
                    position.into(),
                )
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect::<Vec<Location>>()
            })
            .await?;

        if locations.is_empty() {
            Ok(None)
        } else {
            Ok(Some(GotoImplementationResponse::Array(locations)))
        }
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        use al_analysis::queries::references::{document_highlights, HighlightKind};
        let request = params.text_document_position_params;
        let uri = request.text_document.uri;
        let workspace = Arc::clone(&self.workspace);
        let position = request.position.into();
        let highlights = self
            .offload_after_ready("documentHighlight", ReadScope::Document, move || {
                document_highlights(&workspace, &uri, position)
            })
            .await?
            .map_err(|error| internal_error(error.to_string()))?;
        Ok(Some(
            highlights
                .into_iter()
                .map(|(range, kind)| DocumentHighlight {
                    range: range.into(),
                    kind: Some(match kind {
                        HighlightKind::Text => DocumentHighlightKind::TEXT,
                        HighlightKind::Read => DocumentHighlightKind::READ,
                        HighlightKind::Write => DocumentHighlightKind::WRITE,
                    }),
                })
                .collect(),
        ))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri.clone();
        let position = params.text_document_position.position;
        let include_declaration = params.context.include_declaration;
        let start = std::time::Instant::now();

        // run the synchronous reference walk inside `spawn_blocking` so the
        // tokio task can be dropped (via tower-lsp's $/cancelRequest handling)
        // without waiting for the walk to finish. Without this wrapper a pending
        // references query on a large workspace blocks the async task until it
        // completes — the LSP client appears responsive (tower-lsp drops the
        // future) but the CPU is wasted.
        let workspace = Arc::clone(&self.workspace);
        let uri_for_log = uri.clone();
        let result = self
            .offload_after_ready("references", ReadScope::Workspace, move || {
                let core_pos = position.into();
                let locations = al_analysis::queries::references::references(
                    &workspace,
                    &uri,
                    core_pos,
                    include_declaration,
                )
                .map_err(|error| error.to_string())?;
                if locations.is_empty() {
                    Ok::<Option<Vec<Location>>, String>(None)
                } else {
                    Ok::<Option<Vec<Location>>, String>(Some(
                        locations
                            .into_iter()
                            .map(Into::into)
                            .collect::<Vec<Location>>(),
                    ))
                }
            })
            .await?
            .map_err(internal_error)?;

        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri_for_log, line = position.line, col = position.character, count, elapsed_us = elapsed.as_micros() as u64, "references");
        Ok(result)
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri.clone();
        let start = std::time::Instant::now();
        // spawn_blocking for cancel-friendliness on large files.
        let workspace = Arc::clone(&self.workspace);
        let uri_for_log = uri.clone();
        let hierarchical = self.document_symbol_hierarchical.load(Ordering::Relaxed);
        let result = self
            .offload_after_ready("document-symbol", ReadScope::Document, move || {
                al_analysis::queries::symbols::document_symbols(&workspace, &uri).map(|symbols| {
                    if hierarchical {
                        DocumentSymbolResponse::Nested(
                            symbols.into_iter().map(Into::into).collect(),
                        )
                    } else {
                        DocumentSymbolResponse::Flat(al_analysis::lsp::flatten_document_symbols(
                            symbols, &uri,
                        ))
                    }
                })
            })
            .await?;
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri_for_log, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "document_symbol");
        Ok(result)
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let _generation = self.await_ready().await?;
        let uri = &params.text_document.uri;
        let start = std::time::Instant::now();
        let formatting_config = self.workspace.config.read().await.formatting.clone();
        let result = formatting::handle_formatting_with_config(
            self,
            uri,
            &params.options,
            &formatting_config,
        );
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri, edits = count, elapsed_us = elapsed.as_micros() as u64, "formatting");
        Ok(result)
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let _generation = self.await_ready().await?;
        let uri = &params.text_document.uri;
        let start = std::time::Instant::now();
        let formatting_config = self.workspace.config.read().await.formatting.clone();
        let result = formatting::handle_range_formatting_with_config(
            self,
            uri,
            params.range,
            &params.options,
            &formatting_config,
        );
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri, edits = count, elapsed_us = elapsed.as_micros() as u64, "range_formatting");
        Ok(result)
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        let _generation = self.await_ready().await?;
        let uri = &params.text_document.uri;
        let start = std::time::Instant::now();
        let result = handlers::handle_folding_range(self, uri);
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri, ranges = count, elapsed_us = elapsed.as_micros() as u64, "folding_range");
        Ok(result)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = params.text_document.uri.clone();
        let start = std::time::Instant::now();
        // Join the fair queue behind earlier didOpen/didChange writers.
        // Release the guard before the tree walk so later edits can proceed.
        drop(self.workspace.generation_lock.read().await);
        // The tokens come from the open document's own parse, so they are
        // served while the workspace is still loading: the first file opened
        // gets its colors at once instead of after initialization. The work
        // traverses the whole tree, so it runs on the blocking pool.
        let workspace = Arc::clone(&self.workspace);
        let uri_for_log = uri.clone();
        let result = tokio::task::spawn_blocking(move || {
            // A document the server has not loaded and a document with no
            // tokens are both "no result" to the editor.
            let tokens =
                al_analysis::queries::semantic_tokens::semantic_tokens_full(&workspace, &uri)?;
            if tokens.is_empty() {
                return None;
            }
            let lsp_tokens: Vec<SemanticToken> = tokens
                .into_iter()
                .map(|t| SemanticToken {
                    delta_line: t.delta_line,
                    delta_start: t.delta_start,
                    length: t.length,
                    token_type: t.token_type,
                    token_modifiers_bitset: t.token_modifiers,
                })
                .collect();
            Some(SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data: lsp_tokens,
            }))
        })
        .await
        .map_err(|error| internal_error(format!("semantic-tokens worker failed: {error}")))?;
        let count = result
            .as_ref()
            .map(|r| match r {
                SemanticTokensResult::Tokens(t) => t.data.len(),
                SemanticTokensResult::Partial(t) => t.data.len(),
            })
            .unwrap_or(0);
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri_for_log, tokens = count, elapsed_us = elapsed.as_micros() as u64, "semantic_tokens_full");
        Ok(result)
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        if let Some(snapshot) = self.startup_snapshot(uri).await {
            if let Some(help) = al_analysis::queries::signature::signature_help_before_index(
                &self.workspace,
                uri,
                position.into(),
            ) {
                return Ok(self
                    .snapshot_is_current(uri, &Some(snapshot))
                    .then(|| handlers::signature_response(help)));
            }
        }
        let snapshot = self.snapshot_after_ready(uri).await?;
        let revision = self.workspace.package_revision();
        let Some(view) = self.document_workspace(uri).await? else {
            return Ok(None);
        };
        let start = std::time::Instant::now();
        let lookup =
            || handlers::handle_signature_help(&view, uri, position).map_err(internal_error);
        // A local or package signature needs no compiler. If the first editor
        // action is a built-in call, populate the same catalog completion uses.
        let mut result = lookup()?;
        if result.is_none()
            && self
                .workspace
                .builtins
                .read()
                .is_ok_and(|types| types.is_empty())
        {
            self.ensure_builtins_loaded().await?;
            if revision != self.workspace.package_revision()
                || !self.snapshot_is_current(uri, &snapshot)
            {
                return Ok(None);
            }
            result = lookup()?;
        }
        if revision != self.workspace.package_revision()
            || !self.snapshot_is_current(uri, &snapshot)
        {
            return Ok(None);
        }
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri, line = position.line, col = position.character, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "signature_help");
        Ok(result)
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        // The producers read the document store and the file index, which
        // need no generation guard. Make Local scans every indexed file, so
        // holding the guard across it made a `didChange` wait for the scan and
        // every later request wait behind that writer.
        let ready = self.await_indexed(Some(&params.text_document.uri)).await?;
        let Some(requested_text) = self
            .workspace
            .documents
            .get_text_arc(&params.text_document.uri)
        else {
            return Ok(None);
        };
        drop(ready);
        // Read the switch here, where the request can wait for a settings
        // update. The worker's `try_read` treats a held writer as "enabled".
        if !self.workspace.config.read().await.enable_code_actions {
            return Ok(None);
        }
        let CodeActionParams {
            text_document,
            range,
            context,
            ..
        } = params;
        let uri = text_document.uri;
        let flag = al_project::cancel::CancelFlag::default();
        if let Some(older) = self
            .code_action_cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uri.clone(), flag.clone())
        {
            older.cancel();
        }
        // Sets the flag when the request ends or is dropped, as on a client
        // cancel, and removes the entry while it is still this request's.
        let _run = CodeActionRun {
            cancels: &self.code_action_cancels,
            uri: uri.clone(),
            flag: flag.clone(),
        };
        let server = Arc::clone(&self.0);
        let start = std::time::Instant::now();
        let task_uri = uri.clone();
        let result = tokio::task::spawn_blocking(move || {
            al_project::cancel::run_with(&flag, || {
                // Honour the client's `only` filter: a request for `quickfix`
                // must not come back with the `source` actions.
                handlers::handle_code_action(
                    &server,
                    &task_uri,
                    range,
                    &context.diagnostics,
                    context.only.as_ref(),
                )
            })
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "code action worker failed");
            None
        });
        // The worker can finish after typing or closing and reopening the
        // same tab. Even equal client versions need not be the same buffer.
        if self
            .workspace
            .documents
            .get_text_arc(&uri)
            .is_none_or(|now| !Arc::ptr_eq(&requested_text, &now))
        {
            return Ok(None);
        }
        let uri = &uri;
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri, actions = count, elapsed_us = elapsed.as_micros() as u64, "code_action");
        Ok(result)
    }

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        let generation = self.await_ready().await?;
        let uri = &params.text_document.uri;

        // skip diagnostics for virtual symbol cache files.
        if diagnostics::is_cache_path(uri) {
            tracing::debug!(uri = %uri, "diagnostic (pull): skipping cache file");
            return Ok(diagnostics::full_diagnostic_report(vec![]));
        }

        let (text, client_version) = match self.workspace.documents.get_text_and_client_version(uri)
        {
            Some(snapshot) => snapshot,
            None => {
                tracing::debug!(uri = %uri, "diagnostic (pull): document not open, returning empty");
                return Ok(diagnostics::full_diagnostic_report(vec![]));
            }
        };
        drop(generation);

        let start = std::time::Instant::now();
        let diags = diagnostics::compute_diagnostics(self, uri, &text).await;
        let elapsed = start.elapsed();
        let generation = self.workspace.generation_lock.read().await;
        // Only this request's own document invalidates it. An edit elsewhere in
        // the workspace, or the generation bump `did_close` publishes when it
        // has read the saved file back, says nothing about these diagnostics,
        // and answering those with ContentModified made a read request fail for
        // an unrelated change.
        let snapshot_current = self.snapshot_is_current(uri, &Some((text, client_version)));
        drop(generation);
        if !snapshot_current {
            return Err(content_modified_error());
        }
        tracing::debug!(uri = %uri, count = diags.len(), elapsed_us = elapsed.as_micros() as u64, "diagnostic (pull)");

        Ok(diagnostics::full_diagnostic_report(diags))
    }

    async fn workspace_diagnostic(
        &self,
        _params: WorkspaceDiagnosticParams,
    ) -> Result<WorkspaceDiagnosticReportResult> {
        // Project-scope pull diagnostics aggregate parse and syntax errors
        // across every indexed file plus bridge diagnostics for open documents.
        let start = std::time::Instant::now();
        // A pass invalidated by a concurrent edit is recomputed against the new
        // generation rather than answered with ContentModified. After
        // `MAX_OFFLOAD_ATTEMPTS` the newest computed set is reported: a client
        // that polls project diagnostics while the user types has to get an
        // answer, and the debounced push pass corrects whatever moved since.
        let mut reports = Vec::new();
        for attempt in 1..=MAX_OFFLOAD_ATTEMPTS {
            let generation = self.await_indexed(None).await?;
            let revision = self.workspace.generation_revision();
            drop(generation);
            reports = diagnostics::compute_workspace_diagnostics(self)
                .await
                .map_err(|error| internal_error(error.to_string()))?;
            let generation = self.workspace.generation_lock.read().await;
            let moved = self.workspace.generation_revision() != revision;
            drop(generation);
            if !moved {
                break;
            }
            tracing::debug!(
                attempt,
                "workspace generation moved under workspace_diagnostic, recomputing"
            );
        }
        let file_count = reports.len();
        let items = reports
            .into_iter()
            .map(|(uri, version, items)| {
                WorkspaceDocumentDiagnosticReport::Full(WorkspaceFullDocumentDiagnosticReport {
                    uri,
                    version,
                    full_document_diagnostic_report: FullDocumentDiagnosticReport {
                        result_id: None,
                        items,
                    },
                })
            })
            .collect();
        let elapsed = start.elapsed();
        tracing::debug!(
            file_count,
            elapsed_us = elapsed.as_micros() as u64,
            "workspace_diagnostic (pull)"
        );
        Ok(WorkspaceDiagnosticReportResult::Report(
            WorkspaceDiagnosticReport { items },
        ))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let _generation = self.await_indexed(Some(uri)).await?;
        let position = params.text_document_position.position;
        let new_name = params.new_name.clone();
        let start = std::time::Instant::now();
        let result = match definition::handle_rename(self, uri, position, params.new_name) {
            Ok(result) => result,
            // A refusal (a collision, an interface method) is the user's to
            // act on, like a refusal of prepare_rename. Only a workspace state
            // error is internal. The message is a string here, so the same
            // rename is asked again for the kind of error.
            Err(message) => {
                return Err(
                    match al_analysis::queries::rename::rename(
                        &self.workspace,
                        uri,
                        position.into(),
                        &new_name,
                    ) {
                        Err(al_analysis::queries::rename::RenameError::State(_)) | Ok(_) => {
                            internal_error(message)
                        }
                        Err(_) => tower_lsp::jsonrpc::Error::invalid_params(message),
                    },
                )
            }
        };
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri, new_name = %new_name, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "rename");
        Ok(result)
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = &params.text_document.uri;
        let _generation = self.await_indexed(Some(uri)).await?;
        let position = params.position;
        let start = std::time::Instant::now();
        let result = definition::handle_prepare_rename(self, uri, position)
            .map_err(tower_lsp::jsonrpc::Error::invalid_params)?;
        let elapsed = start.elapsed();
        tracing::debug!(uri = %uri, line = position.line, col = position.character, found = result.is_some(), elapsed_us = elapsed.as_micros() as u64, "prepare_rename");
        Ok(result)
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        let start = std::time::Instant::now();
        // Up to 10 000 results from a workspace-wide scan: run it on the
        // blocking pool like `references`/`documentSymbol` already do, so a
        // broad query cannot stall the executor driving every other request.
        let workspace_handle = Arc::clone(&self.workspace);
        let query = params.query.clone();
        let result = self
            .offload_after_ready("workspace-symbol", ReadScope::Workspace, move || {
                workspace::handle_workspace_symbol(&workspace_handle, &query)
            })
            .await?;
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(query = %params.query, count, elapsed_us = elapsed.as_micros() as u64, "workspace_symbol");
        Ok(result)
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let uri = &params.text_document.uri;
        let range = params.range;
        // `ensure_builtins_loaded` awaits the semantic bridge; the generation
        // guard is released before that await (see `snapshot_after_ready`).
        let snapshot = self.snapshot_after_ready(uri).await?;
        self.ensure_builtins_loaded().await?;
        if !self.snapshot_is_current(uri, &snapshot) {
            return Ok(None);
        }
        let start = std::time::Instant::now();
        let result = handlers::handle_inlay_hint(self, uri, range)
            .await
            .map_err(internal_error)?;
        if !self.snapshot_is_current(uri, &snapshot) {
            return Ok(None);
        }
        let elapsed = start.elapsed();
        let count = result.as_ref().map(|v| v.len()).unwrap_or(0);
        tracing::debug!(uri = %uri, hints = count, elapsed_us = elapsed.as_micros() as u64, "inlay_hint");
        Ok(result)
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        // Another tab may still be replacing a discarded edit in the index.
        // Wait for that publication, then let didChange run during the count.
        let uri = &params.text_document.uri;
        drop(self.await_indexed(Some(uri)).await?);
        let start = std::time::Instant::now();
        let workspace = Arc::clone(&self.workspace);
        let task_uri = uri.clone();
        #[cfg(test)]
        let hold = self.code_lens_hold.lock().unwrap().clone();
        let entries = crate::server::cancel::cancellable(async move {
            crate::server::cancel::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(hold) = hold {
                    hold.wait();
                    hold.wait();
                }
                al_analysis::queries::code_lens::code_lens(&workspace, &task_uri)
            })
            .await
        })
        .await
        .map_err(|error| internal_error(error.to_string()))?
        .map_err(internal_error)?;
        let elapsed = start.elapsed();
        let count = entries.len();
        tracing::debug!(uri = %uri, lenses = count, elapsed_us = elapsed.as_micros() as u64, "code_lens");
        if entries.is_empty() {
            return Ok(None);
        }
        use al_analysis::queries::code_lens::CodeLensKind;
        let lenses: Vec<CodeLens> = entries
            .into_iter()
            .map(|e| {
                let command_id = e.kind.command_id();
                let data = match &e.kind {
                    CodeLensKind::Reference(count) => {
                        serde_json::json!({ "kind": "reference", "count": count })
                    }
                    CodeLensKind::Profiler(label) => {
                        serde_json::json!({ "kind": "profiler", "label": label })
                    }
                    CodeLensKind::Test(status) => {
                        serde_json::json!({ "kind": "test", "status": status })
                    }
                    CodeLensKind::Subscribers(count) => {
                        serde_json::json!({ "kind": "subscribers", "count": count })
                    }
                    CodeLensKind::EventSource(label) => {
                        serde_json::json!({ "kind": "eventSource", "label": label })
                    }
                };
                let lsp_range: Range = e.range.into();
                let arguments = match &e.kind {
                    // Position the handler at the lens's symbol so it can run
                    // the reference search / resolve the profiled procedure.
                    CodeLensKind::Reference(_)
                    | CodeLensKind::Profiler(_)
                    | CodeLensKind::Subscribers(_)
                    | CodeLensKind::EventSource(_) => Some(vec![
                        serde_json::json!({ "uri": uri, "position": lsp_range.start }),
                    ]),
                    // `al.runTest` needs the codeunit/method, not a position.
                    CodeLensKind::Test(_) => e
                        .test_target
                        .as_ref()
                        .and_then(|t| serde_json::to_value(t).ok())
                        .map(|v| vec![v]),
                };
                CodeLens {
                    range: lsp_range,
                    command: Some(Command {
                        title: e.title,
                        command: command_id.to_string(),
                        arguments,
                    }),
                    data: Some(data),
                }
            })
            .collect();
        Ok(Some(lenses))
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        tracing::info!(command = %params.command, "execute_command");
        // An optional `config` argument names the launch configuration to act
        // on, following the convention `al_debug` already established. A
        // blank one, or one that is no string, is refused before any work
        // instead of falling back to the first configuration.
        let requested_config = match params
            .arguments
            .first()
            .and_then(|value| value.get("config"))
        {
            None => None,
            Some(serde_json::Value::String(name)) if !name.trim().is_empty() => {
                Some(name.trim().to_string())
            }
            Some(_) => {
                return Err(tower_lsp::jsonrpc::Error::invalid_params(
                    "'config' must be the name of a launch configuration when supplied",
                ))
            }
        };
        let requested_config = requested_config.as_deref();
        // Wait for a usable workspace, then release the generation read guard
        // before running the command. `al.compile` spawns `dotnet alc` and
        // `al.runTest` drives a whole test run; holding the guard across either
        // queued `did_change`'s writer behind it, so the editor stopped
        // accepting AL edits until the build finished. Every command clones
        // the project state it needs (`commands::compile` takes root, package
        // cache, packages and config up front) or takes its own guard while
        // publishing a replacement generation.
        // `al.reindex` and `al.getStatus` also run when initialization failed:
        // a reindex is the way out of the Failed state without a restart.
        match params.command.as_str() {
            "al.reindex" | "al.getStatus" => {}
            // A click on an existing lens can arrive before the editor asks
            // for fresh counts. Give it the same view of discarded buffers.
            "al.findReferences" | "al.showSubscribers" | "al.showEventSource" => {
                let (uri, _) = commands::lens_target(&params.arguments, &params.command)
                    .map_err(internal_error)?;
                drop(self.await_indexed(Some(&uri)).await?);
            }
            _ => drop(self.await_ready().await?),
        }
        // A command can build, run tests or download from feeds, so it uses
        // the trust decision as it stands now.
        self.refresh_trust().await;
        // And the manifest and debug configuration as they stand now, as the
        // daemon reads them before each request: the client may have no file
        // watcher, or deliver the event for a save after the command.
        {
            let _publication = self.workspace.generation_lock.write().await;
            self.refresh_disk_manifest().await;
        }

        let start = std::time::Instant::now();
        let result = match params.command.as_str() {
            "al.downloadSymbols" | "al.downloadSymbolsNuget" => {
                workspace::download_symbols_command(
                    self,
                    workspace::DownloadSource::NuGet,
                    requested_config,
                )
                .await;
                Ok(None)
            }
            "al.downloadSymbolsServer" => {
                workspace::download_symbols_command(
                    self,
                    workspace::DownloadSource::Server,
                    requested_config,
                )
                .await;
                Ok(None)
            }
            "al.clearSymbolCache" => {
                commands::clear_symbol_cache(self).await;
                Ok(None)
            }
            "al.formatFile" => {
                commands::format_file(self, &params.arguments).await;
                Ok(None)
            }
            "al.sortMembers" => {
                commands::sort_members(self, &params.arguments).await;
                Ok(None)
            }
            "al.lintFile" => {
                commands::lint_file(self, &params.arguments).await;
                Ok(None)
            }
            "al.getStatus" => Ok(Some(
                commands::get_status(self).await.map_err(internal_error)?,
            )),
            "al.reindex" => {
                commands::reindex(&self.0).await;
                Ok(None)
            }
            "al.compile" => {
                commands::compile(self).await;
                Ok(None)
            }
            "al.applyRecommendedSettings" => {
                commands::apply_recommended_settings(self).await;
                Ok(None)
            }
            // Each CodeLens-backed command returns `Some(..)` so a click
            // performs the action instead of silently hitting the catch-all.
            "al.findReferences" => Ok(Some(
                commands::find_references(self, &params.arguments)
                    .await
                    .map_err(internal_error)?,
            )),
            "al.showSubscribers" => Ok(Some(
                commands::show_subscribers(self, &params.arguments)
                    .await
                    .map_err(internal_error)?,
            )),
            "al.showEventSource" => Ok(Some(
                commands::show_event_source(self, &params.arguments)
                    .await
                    .map_err(internal_error)?,
            )),
            "al.doctor" => Ok(Some(
                commands::doctor(self.workspace.clone(), &self.client)
                    .await
                    .map_err(internal_error)?,
            )),
            "al.showReport" => Ok(Some(
                commands::show_report(self, &params.arguments)
                    .await
                    .map_err(internal_error)?,
            )),
            "al.showProfiler" => Ok(Some(
                commands::show_profiler(self, &params.arguments).map_err(internal_error)?,
            )),
            "al.runTest" => Ok(Some(commands::run_test(self, &params.arguments).await)),
            _ => {
                tracing::warn!(command = %params.command, "Unknown command");
                Ok(None)
            }
        };
        let elapsed = start.elapsed();
        tracing::debug!(command = %params.command, elapsed_us = elapsed.as_micros() as u64, "execute_command");
        result
    }
}

pub async fn run_lsp() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::build(AlLsp::new)
        .custom_method("experimental/runnables", AlLsp::runnables)
        .finish();
    Server::new(stdin, stdout, socket).serve(service).await;
}

pub(crate) fn resolve_explorer_binary() -> std::result::Result<std::path::PathBuf, String> {
    if let Some(explicit) = std::env::var_os("AL_EXPLORER_PATH") {
        let path = std::path::PathBuf::from(explicit);
        if path.as_os_str().is_empty() {
            return Err("AL_EXPLORER_PATH is empty".to_string());
        }
        if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(path);
        }
        return Err(format!(
            "AL_EXPLORER_PATH does not identify a file: {}",
            path.display()
        ));
    }

    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot locate the running al-lsp executable: {error}"))?;
    let binary_name = if cfg!(windows) {
        "al-explorer.exe"
    } else {
        "al-explorer"
    };
    let parent = executable
        .parent()
        .ok_or_else(|| format!("al-lsp executable has no parent: {}", executable.display()))?;
    let candidates = [
        parent.join(binary_name),
        parent
            .parent()
            .map(|directory| directory.join(binary_name))
            .unwrap_or_default(),
    ];
    candidates
        .into_iter()
        .find(|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
        .ok_or_else(|| {
            format!(
                "the al-explorer sidecar was not found beside {} (set AL_EXPLORER_PATH explicitly)",
                executable.display()
            )
        })
}

fn build_runnables(
    uri: &Url,
    file_path: &std::path::Path,
    cwd: &std::path::Path,
    explorer: &std::path::Path,
    has_project: bool,
    test_codeunits: &[al_analysis::queries::tests::TestCodeunit],
    position: Option<Position>,
) -> Vec<Runnable> {
    let program = explorer.to_string_lossy().into_owned();
    let shell = |label: String, args: Vec<String>, location: Option<LocationLink>| Runnable {
        label,
        location,
        kind: "shell",
        args: ShellRunnableArgs {
            environment: std::collections::HashMap::new(),
            cwd: cwd.to_path_buf(),
            program: program.clone(),
            args,
        },
    };

    let mut runnables = Vec::new();
    if has_project {
        runnables.push(shell(
            "AL: Compile project".to_string(),
            vec![
                "compile".to_string(),
                "--project".to_string(),
                cwd.display().to_string(),
            ],
            None,
        ));
    }
    runnables.push(shell(
        "AL: Lint current file".to_string(),
        vec!["lint".to_string(), file_path.display().to_string()],
        None,
    ));

    // "Runnable at cursor": when the client sends a position, only the test
    // whose declaration the cursor sits on (or inside, up to the next test)
    // is returned. Without a position the whole file's tests are listed.
    let cursor_line = position.map(|position| position.line);
    let file_tests: Vec<(&al_analysis::queries::tests::TestCodeunit, u32)> = test_codeunits
        .iter()
        .filter(|codeunit| paths_equivalent(std::path::Path::new(&codeunit.file), file_path))
        .flat_map(|codeunit| {
            codeunit
                .tests
                .iter()
                .map(move |test| (codeunit, test.line.saturating_sub(1)))
        })
        .collect();
    // The innermost test declaration at or above the cursor.
    let selected_line = cursor_line.and_then(|cursor| {
        file_tests
            .iter()
            .map(|(_, line)| *line)
            .filter(|line| *line <= cursor)
            .max()
    });

    for codeunit in test_codeunits
        .iter()
        .filter(|codeunit| paths_equivalent(std::path::Path::new(&codeunit.file), file_path))
    {
        for test in &codeunit.tests {
            // Test discovery reports human-readable 1-based lines. LSP ranges
            // are zero-based, including the custom Zed runnable location.
            let line = test.line.saturating_sub(1);
            if cursor_line.is_some() && selected_line != Some(line) {
                continue;
            }
            let range = Range {
                start: Position { line, character: 0 },
                end: Position { line, character: 0 },
            };
            runnables.push(shell(
                format!("AL: Test {}.{}", codeunit.name, test.name),
                vec![
                    "test-run".to_string(),
                    codeunit.id.to_string(),
                    "--name".to_string(),
                    codeunit.name.clone(),
                    "--method".to_string(),
                    test.name.clone(),
                ],
                Some(LocationLink {
                    origin_selection_range: None,
                    target_uri: uri.clone(),
                    target_range: range,
                    target_selection_range: range,
                }),
            ));
        }
    }
    runnables
}

/// Whether `uri` names the `app.json` or a debug configuration file of the
/// project at `root`. A watcher glob also matches the files of an app nested
/// in the project, which are not the loaded project's.
fn is_project_file(root: &std::path::Path, uri: &Url) -> bool {
    let Ok(path) = uri.to_file_path() else {
        return false;
    };
    let [zed_debug, vscode_launch] = al_bc::launch::launch_file_paths(root);
    [root.join("app.json"), zed_debug, vscode_launch]
        .iter()
        .any(|file| file.file_name() == path.file_name() && paths_equivalent(file, &path))
}

fn paths_equivalent(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Whether two parsed configurations hold the same settings.
///
/// `AlConfig` has no `PartialEq`, so the serialized forms are compared.
/// `code_analyzers_set` is not serialized and is compared on its own: it tells
/// an explicit empty analyzer list from an unset one.
pub(crate) fn same_settings(
    a: &al_project::config::AlConfig,
    b: &al_project::config::AlConfig,
) -> bool {
    a.code_analyzers_set == b.code_analyzers_set
        && matches!(
            (serde_json::to_value(a), serde_json::to_value(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

#[cfg(test)]
mod code_lens_tests;
#[cfg(test)]
mod completion_tests;
#[cfg(test)]
mod review_a2_tests;
#[cfg(test)]
mod semantic_tokens_tests;
#[cfg(test)]
mod startup_diagnostics_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod watched_files_tests;
