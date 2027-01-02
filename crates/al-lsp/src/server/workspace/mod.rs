//! Project and workspace management.
//!
//! Handles workspace initialization: discovering the project, loading packages,
//! scanning workspace .al files, and initializing the semantic bridge lazily.
//! Auto-downloads missing BC symbol packages via BC server (launch.json) or NuGet.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use al_workspace::Workspace;
use tower_lsp::lsp_types::*;
use tower_lsp::Client;
use tracing::{info, warn};

use super::lsp::LspSessionState;
use super::{diagnostics, AlServer, WorkspaceInitState};

/// Initialization state that belongs to one server, not to the process.
#[derive(Debug, Default)]
pub(crate) struct InitControls {
    /// Fixed at initialize. Source navigation spans explicit workspace
    /// folders; project discovery, settings and commands still use root_uri.
    pub(crate) source_folders: std::sync::OnceLock<Arc<[PathBuf]>>,
    /// File identities observed before staging the published primary index.
    pub(crate) primary_packages: std::sync::Mutex<Option<(u64, PackageFiles)>>,
    /// True while a settings prompt is open. One prompt at a time per server.
    pub(crate) settings_prompt_open: Arc<AtomicBool>,
    /// A reindex can replace the caller while the editor still shows its
    /// question. Keep at most one unanswered download prompt per server.
    download_prompt: Arc<tokio::sync::Mutex<()>>,
    /// Held by each blocking source scan or package load, so at most one runs per server.
    pub(crate) index_build: Arc<tokio::sync::Mutex<()>>,
    /// The generation revision also advances on every keystroke. Only disk
    /// publications can obsolete a scan: open buffers are replayed at commit.
    disk_revision: std::sync::atomic::AtomicU64,
    /// A receiver spans both publications of a project-file notification.
    /// Dropping the last receiver also releases waiters on errors or abort.
    pub(crate) manifest_batches: tokio::sync::watch::Sender<()>,
    /// Survives replacement of an automatic reindex by a manual one.
    pub(crate) rediscovery_pending: AtomicBool,
    #[cfg(test)]
    pub(crate) before_publish:
        std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>>,
    /// The gaps [`warn_incomplete_index`] last told the user about.
    shown_gaps: std::sync::Mutex<Vec<al_source::file_index::IndexGap>>,
    /// Tests hold the source scan here: two waits, one when it starts and
    /// one before it scans.
    #[cfg(test)]
    pub(crate) scan_hold: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
    /// How many source scans have started.
    #[cfg(test)]
    pub(crate) scans_started: Arc<std::sync::atomic::AtomicUsize>,
}

impl InitControls {
    pub(crate) fn record_primary_packages(
        &self,
        workspace: &Workspace,
        files: Option<PackageFiles>,
    ) {
        *self
            .primary_packages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            files.map(|files| (workspace.package_revision(), files));
    }

    /// Wait outside the generation lock. A project-file notification can
    /// publish twice, first the command manifest, then the source settings.
    /// Never spend the retry between those two publications.
    async fn scan_revision(&self, quiet: Duration) -> u64 {
        loop {
            let revision = self.disk_revision.load(Ordering::Acquire);
            if !self.manifest_batches.is_closed() {
                self.manifest_batches.closed().await;
                continue;
            }
            if !quiet.is_zero() {
                tokio::time::sleep(quiet).await;
                if revision != self.disk_revision.load(Ordering::Acquire)
                    || !self.manifest_batches.is_closed()
                {
                    continue;
                }
            }
            return revision;
        }
    }

    /// Called under the generation write lock, alongside the disk update.
    pub(crate) fn note_disk_publication(&self) {
        self.disk_revision.fetch_add(1, Ordering::Release);
    }

    /// A staged scan covers the disk at this revision. Check under the
    /// generation guard before previewing it or installing its indexes.
    pub(super) fn scan_is_current(&self, revision: u64) -> bool {
        self.disk_revision.load(Ordering::Acquire) == revision
    }
}

/// Clears the prompt flag when dropped, so an aborted or panicking prompt task frees the flag.
struct SettingsPromptGuard(Arc<AtomicBool>);

impl Drop for SettingsPromptGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Where to download symbol packages from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DownloadSource {
    /// From a running BC instance (uses .zed/debug.json connection details).
    Server,
    /// From NuGet package feeds.
    NuGet,
}

impl DownloadSource {
    /// User-facing name for status messages.
    fn display_name(self) -> &'static str {
        match self {
            DownloadSource::Server => "BC server",
            DownloadSource::NuGet => "NuGet",
        }
    }
}

#[derive(Debug, Default)]
struct DownloadBatch {
    paths: Vec<PathBuf>,
    failures: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct WorkspaceInitError(String);

fn publish_ready(state: &Option<tokio::sync::watch::Sender<WorkspaceInitState>>) {
    if let Some(state) = state {
        state.send_replace(WorkspaceInitState::Ready);
    }
}

/// Tell the user which source files the index is missing, once for each change
/// of that set. The results of references, rename and search have no field
/// for a warning in the editor protocol.
pub(crate) async fn warn_incomplete_index(
    workspace: &Workspace,
    client: &Client,
    controls: &InitControls,
) {
    let gaps = workspace.file_index.gaps();
    {
        let mut shown = controls
            .shown_gaps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *shown == gaps {
            return;
        }
        shown.clone_from(&gaps);
    }
    if let Some(warning) = al_source::file_index::incomplete_index_warning(&gaps) {
        client
            .show_message(
                MessageType::WARNING,
                format!("{warning} References, rename and search leave these files out."),
            )
            .await;
    }
}

fn session_cancelled(session: &Option<LspSessionState>) -> bool {
    session.as_ref().is_some_and(LspSessionState::is_cancelled)
}

// Manifest identity alone cannot distinguish separate builds of the same app.
pub(crate) type PackageFiles = Vec<(PathBuf, al_source::file_index::FileMetadata)>;

pub(crate) fn package_files(paths: &[PathBuf]) -> Option<PackageFiles> {
    paths
        .iter()
        .map(|path| {
            Some((
                path.canonicalize().ok()?,
                al_source::file_index::FileMetadata::read(path)?,
            ))
        })
        .collect()
}

struct StagedIndexes {
    package_files: Option<PackageFiles>,
    staged_files: al_source::file_index::FileIndex,
    staged_symbols: al_symbols::SymbolIndex,
    loaded_packages: Vec<al_symbols::model::SymbolPackage>,
    failures: Vec<al_symbols::PackageLoadFailure>,
}

async fn stage_project_indexes(
    workspace_root: &Path,
    project: &al_project::project::AlProject,
    controls: &InitControls,
    client: &Client,
    session: &Option<LspSessionState>,
    preview: Option<tokio::sync::oneshot::Sender<Vec<al_workspace::IndexedFile>>>,
) -> Result<Option<StagedIndexes>, WorkspaceInitError> {
    // Stage source and package indexes independently from the active
    // workspace. A failed reindex must not publish new source files
    // alongside the previous package/project generation.
    let folders = controls.source_folders.get().cloned();
    let source_root = project.root.clone();
    let workspace_root = workspace_root.to_path_buf();
    // Waits for a blocking scan or load of an earlier reindex to finish. The guard
    // moves into the closure, so it is released when the closure returns, even if
    // this task was aborted.
    let build_lock = controls.index_build.clone().lock_owned().await;
    #[cfg(test)]
    let (scan_hold, scans_started) = (
        controls.scan_hold.lock().unwrap().clone(),
        Arc::clone(&controls.scans_started),
    );
    let scan = tokio::task::spawn_blocking(move || {
        let _build_lock = build_lock;
        #[cfg(test)]
        {
            scans_started.fetch_add(1, Ordering::SeqCst);
            if let Some(hold) = scan_hold {
                hold.wait();
                hold.wait();
            }
        }
        let staged = al_source::file_index::FileIndex::new();
        let pool = al_symbols::index_pool::index_pool();
        // Discovery picks the command project and its initial packages. When the
        // editor opened its parent, source navigation spans the sibling apps.
        let scan = if let Some(folders) = folders {
            staged.scan_folders_in(&folders, pool.as_deref())
        } else if source_root.parent() == Some(workspace_root.as_path()) {
            staged.scan_child_trees_in(&workspace_root, pool.as_deref(), |child| {
                child == source_root || al_project::project::load_app_manifest(child).is_ok()
            })
        } else {
            staged.scan_reporting_in(&source_root, pool.as_deref())
        };
        scan.map(|(count, _)| {
            // project_snapshot reads the live index, which must not change
            // until packages are ready. Share just the scan's parse Arcs
            // with the file-local pass, without copying any source or tree.
            if let Some(preview) = preview.filter(|tx| !tx.is_closed()) {
                let files = staged
                    .files
                    .iter()
                    .filter_map(|file| {
                        let path = file.key();
                        Some(al_workspace::IndexedFile {
                            entry: staged.cached_parse_entry(path)?,
                            path: path.clone(),
                            objects: Vec::new(),
                        })
                    })
                    .collect();
                let _ = preview.send(files);
            }
            (staged, count)
        })
    });
    let (staged_files, count) = match scan.await {
        Ok(Ok(staged)) => staged,
        Ok(Err(error)) => {
            tracing::error!(%error, "AL workspace source scan failed");
            let message = format!(
                "AL workspace initialization failed; no partial source index was published: {error}"
            );
            client
                .show_message(MessageType::ERROR, message.clone())
                .await;
            return Err(WorkspaceInitError(message));
        }
        Err(error) => {
            let message = format!("AL workspace source-index worker failed: {error}");
            tracing::error!(%error, "AL workspace source-index worker failed");
            client
                .show_message(MessageType::ERROR, message.clone())
                .await;
            return Err(WorkspaceInitError(message));
        }
    };
    if session_cancelled(session) {
        return Ok(None);
    }
    if count > 0 {
        info!(count, "Scanned workspace .al files");
    }

    // load already-cached packages BEFORE flipping `ready` so
    // that warm-start queries (the common case) see complete symbol
    // coverage. The package-download prompt path still signals ready
    // before user interaction so a missing-dependencies dialog
    // doesn't strand the editor — but warm starts no longer race
    // package symbol load against the first hover/completion.
    let package_paths = project.packages.clone();
    let build_lock = controls.index_build.clone().lock_owned().await;
    // One unreadable `.app` (an interrupted download) skips that
    // package only, as the daemon's start does in al-workspace.
    let (staged_symbols, loaded_packages, failures, package_files) =
        match tokio::task::spawn_blocking(move || {
            let _build_lock = build_lock;
            let staged = al_symbols::SymbolIndex::new();
            let cache = al_symbols::cache::SymbolCache::default_location();
            let files = package_files(&package_paths);
            let (loaded, failures) = staged.load_packages_cached_lenient(&package_paths, &cache);
            staged.load_runtime_enums();
            (staged, loaded, failures, files)
        })
        .await
        {
            Ok(staged) => staged,
            Err(error) => {
                let message = format!("AL workspace package-index worker failed: {error}");
                tracing::error!(%error, "AL workspace package-index worker failed");
                client
                    .show_message(MessageType::ERROR, message.clone())
                    .await;
                return Err(WorkspaceInitError(message));
            }
        };
    show_package_load_failures(client, &failures).await;
    if session_cancelled(session) {
        return Ok(None);
    }
    if !project.packages.is_empty() {
        info!(
            loaded = loaded_packages.len(),
            total_symbols = staged_symbols.len(),
            "Staged symbol packages (pre-ready)"
        );
    }
    Ok(Some(StagedIndexes {
        package_files,
        staged_files,
        staged_symbols,
        loaded_packages,
        failures,
    }))
}

/// Initialize the workspace: discover toolchain, load packages, scan files.
///
/// Called from the background task spawned by the `initialized` notification
/// handler. A project/source/package failure before a complete generation is
/// returned to the caller and retained as a failed server state.
///
/// `init_state` is set to Ready as soon as the file and warm package scans are
/// complete so request handlers do not wait for an interactive cold-download
/// prompt. Reindex passes `None` because an existing generation remains usable.
pub(crate) async fn initialize_workspace(
    workspace: Arc<Workspace>,
    client: Client,
    root_uri: Option<Url>,
    init_state: Option<tokio::sync::watch::Sender<WorkspaceInitState>>,
    mut diagnostic_state: Option<diagnostics::DiagnosticPublicationState>,
    controls: &InitControls,
) -> Result<(), WorkspaceInitError> {
    let session = diagnostic_state.as_ref().map(|state| state.session.clone());
    if session_cancelled(&session) {
        return Ok(());
    }
    client
        .log_message(MessageType::INFO, "AL workspace: initializing...")
        .await;

    // find_toolchain() does sync filesystem traversal (PATH walk, ALTool
    // probe) which can take tens of ms — must run on a blocking thread so
    // we don't stall the tokio runtime during init.
    let toolchain_root = root_uri.as_ref().and_then(|uri| uri.to_file_path().ok());
    let toolchain_result = tokio::task::spawn_blocking(move || {
        al_project::toolchain::find_toolchain_for(toolchain_root.as_deref())
    })
    .await
    .unwrap_or_else(|join_err| {
        Err(al_project::errors::DiscoveryError::Io(
            std::io::Error::other(format!("find_toolchain task panicked: {join_err}")),
        ))
    });
    if session_cancelled(&session) {
        return Ok(());
    }
    match toolchain_result {
        Ok(tc) => {
            info!(version = %tc.version, "Found AL toolchain");
            al_workspace::set_toolchain(&workspace, tc.clone()).await;

            // Load matching built-ins and cached error codes without starting the bridge.
            load_caches_from_disk(&workspace, &tc.version).await?;
        }
        Err(e) => {
            warn!(error = %e, "AL toolchain not found (continuing without)");
            refresh_offline_builtins(&workspace, &e).await;
            client
                .show_message(MessageType::WARNING, format!("AL toolchain not found: {e}"))
                .await;
        }
    }

    let workspace_root = match root_uri.as_ref() {
        Some(uri) => match uri.to_file_path() {
            Ok(path) => Some(path),
            // Local source folders cannot supply a command project for a remote root.
            Err(()) if controls.source_folders.get().is_some() => None,
            Err(()) => {
                warn!(%uri, "non-file workspace URI; starting in open-document syntax mode");
                client
                    .show_message(
                        MessageType::INFO,
                        format!(
                            "Workspace URI '{uri}' is not a local file URI; project indexing is unavailable"
                        ),
                    )
                    .await;
                publish_ready(&init_state);
                return Ok(());
            }
        },
        None => Some(std::env::current_dir().map_err(|error| {
            WorkspaceInitError(format!(
                "workspace root was not supplied and the current directory is unavailable: {error}"
            ))
        })?),
    };

    // Rediscover the project as well as its sources on a conflict. A manifest
    // can change scan scope, preprocessor settings and packages together.
    let mut retried = false;
    let mut quiet = Duration::ZERO;
    let (project, loaded_packages) = loop {
        let revision = if let Some(session) = &session {
            tokio::select! {
                biased;
                () = session.until_cancelled() => return Ok(()),
                revision = controls.scan_revision(quiet) => revision,
            }
        } else {
            controls.scan_revision(quiet).await
        };
        let startup = diagnostic_state
            .as_ref()
            .and_then(|state| state.startup.as_ref())
            .map(|(pass, _)| (pass.as_ref(), revision));
        let Some((project, indexes)) = stage_workspace_indexes(
            &workspace,
            workspace_root.as_deref(),
            controls,
            &client,
            &session,
            startup,
        )
        .await?
        else {
            return Ok(());
        };
        #[cfg(test)]
        if let Some(pause) = controls.before_publish.get() {
            let (resume, wait) = tokio::sync::oneshot::channel();
            pause.send(resume).unwrap();
            wait.await.unwrap();
        }
        if session_cancelled(&session) {
            return Ok(());
        }
        if let Some(packages) =
            publish_complete_generation(&workspace, controls, revision, indexes, project.clone())
                .await
        {
            break (project, packages);
        }
        if !retried {
            retried = true;
            continue;
        }
        let needs_recovery = init_state
            .as_ref()
            .is_some_and(|state| !matches!(*state.borrow(), WorkspaceInitState::Ready));
        if !needs_recovery && !controls.rediscovery_pending.load(Ordering::Acquire) {
            return Err(WorkspaceInitError(
                "Files continued changing during indexing. The current index was kept. Run al.reindex when changes settle.".into(),
            ));
        }
        // Startup, failed-start recovery and project removal have no usable fallback.
        // Keep one pending scan in this cancellable task. Continuous changes
        // only reset the quiet interval, never enqueue additional scans.
        quiet = (quiet * 2).clamp(Duration::from_millis(100), Duration::from_secs(2));
    };
    publish_ready(&init_state);
    warn_incomplete_index(&workspace, &client, controls).await;

    // Asked after the startup diagnostics are out, since the editor may leave
    // the prompt open and the project needs no answer to be checked.
    let mut download_prompt = None;
    if let Some(project) = project {
        let deps = missing_dependencies(&project.all_dependencies(), &loaded_packages);
        if !deps.is_empty() {
            // A download into this folder would be refused, so the user is
            // told why the symbols are missing instead of being asked.
            if let Some(refusal) = refuse_symbol_download_into(&project.root, &project.packages_dir)
            {
                let message = format!(
                    "AL project has {} missing symbol package(s). {refusal}",
                    deps.len()
                );
                client.show_message(MessageType::WARNING, message).await;
            } else {
                download_prompt = Some((project.clone(), deps));
            }
        }

        log_source_availability(&project.packages);
    }

    if session_cancelled(&session) {
        return Ok(());
    }
    client
        .log_message(MessageType::INFO, "AL workspace: ready")
        .await;

    // Both are sent from their own task, so project diagnostics do not wait for
    // the answer. `controls.settings_prompt_open` keeps one prompt open per server.
    let should_prompt = tokio::task::spawn_blocking(settings_prompt_needed)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("settings prompt check panicked: {e}");
            false
        });
    if session_cancelled(&session) {
        return Ok(());
    }
    if !controls.settings_prompt_open.swap(true, Ordering::AcqRel) {
        // Built before the spawn. A task dropped before its first poll never
        // runs its body, but the captured guard still drops and clears the flag.
        let guard = SettingsPromptGuard(Arc::clone(&controls.settings_prompt_open));
        let client = client.clone();
        let session = session.clone();
        let workspace = Arc::clone(&workspace);
        tokio::spawn(async move {
            let _guard = guard;
            if should_prompt {
                offer_settings(&client, &session).await;
            }
            // After the answer, so a new user sees one notice at a time.
            offer_doctor(&workspace, &client, &session).await;
        });
    }

    if let Some(diagnostic_state) = &mut diagnostic_state {
        if diagnostic_state.session.is_cancelled() {
            return Ok(());
        }
        reset_index_diagnostics(&workspace, diagnostic_state).await;
        if let Some((start, restored)) = &mut diagnostic_state.startup {
            start.ready.send_replace(Some(true));
            start.prepare_initial_publish(restored).await;
        }
        publish_project_diagnostics(&workspace, &client, diagnostic_state).await;
    }

    if let Some((project, deps)) = download_prompt {
        if session_cancelled(&session) {
            return Ok(());
        }
        if download_missing_symbols(&workspace, &client, &session, &project, &deps, controls).await
        {
            if session_cancelled(&session) {
                return Ok(());
            }
            if let Some(diagnostic_state) = &diagnostic_state {
                publish_after_symbol_refresh(&workspace, &client, diagnostic_state).await;
            }
        }
    }
    Ok(())
}

async fn stage_workspace_indexes(
    workspace: &Workspace,
    workspace_root: Option<&Path>,
    controls: &InitControls,
    client: &Client,
    session: &Option<LspSessionState>,
    startup: Option<(&diagnostics::StartupPass, u64)>,
) -> Result<Option<(Option<al_project::project::AlProject>, StagedIndexes)>, WorkspaceInitError> {
    let project = match workspace_root
        .map(al_project::project::find_project)
        .transpose()
    {
        Ok(project) => project,
        Err(e @ al_project::errors::DiscoveryError::NoProjectFound { .. }) => {
            warn!(error = %e, "No AL project found (continuing without packages)");
            client
                .show_message(MessageType::INFO, format!("No AL project found: {e}"))
                .await;
            None
        }
        Err(error) => {
            tracing::error!(%error, "AL project discovery failed");
            let message = format!("AL workspace initialization failed: {error}");
            client
                .show_message(MessageType::ERROR, message.clone())
                .await;
            return Err(WorkspaceInitError(message));
        }
    };
    match (workspace_root, project) {
        (Some(root), Some(mut project)) => {
            let symbol_config = workspace.config.read().await.clone();
            if let Err(error) = project.apply_symbol_settings(&symbol_config) {
                tracing::error!(%error, "configured symbol package folders could not be scanned");
                let message = format!("AL workspace initialization failed: {error}");
                client
                    .show_message(MessageType::ERROR, message.clone())
                    .await;
                return Err(WorkspaceInitError(message));
            }
            info!(
                name = %project.app_json.name,
                packages = project.packages.len(),
                "Found AL project"
            );
            // Read and write the shared dependency source summaries as the
            // daemon and MCP server do. Without this every editor start parses
            // every embedded .al file of the dependencies again.
            crate::server::daemon::persist_dependency_source_summaries(workspace, &project.root);

            // A small workspace can finish parsing long before its dependency
            // symbols load. Prefer the verified preview, then use the new
            // scan on a cache miss. Give the preview its own cancellation
            // flag so its worker stops between files once indexing wins.
            let indexes = if let Some((startup, revision)) = startup {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let preview = (!project.packages.is_empty()
                    && symbol_config.diagnostics_scope
                        == al_project::config::DiagnosticsScope::Project)
                    .then_some(tx);
                let staging =
                    stage_project_indexes(root, &project, controls, client, session, preview);
                tokio::pin!(staging);
                tokio::select! {
                    result = &mut staging => result,
                    () = crate::server::cancel::cancellable(async {
                        startup.show_while_indexing(&project).await;
                        startup.show_scanned_files(&project.root, revision, rx).await;
                    }) => staging.await,
                }
            } else {
                stage_project_indexes(root, &project, controls, client, session, None).await
            };
            Ok(indexes?.map(|indexes| (Some(project), indexes)))
        }
        _ => {
            let folders = controls
                .source_folders
                .get()
                .cloned()
                .unwrap_or_else(|| workspace_root.into_iter().map(Path::to_owned).collect());
            let build_lock = controls.index_build.clone().lock_owned().await;
            let (staged_files, count) = match tokio::task::spawn_blocking(move || {
                let _build_lock = build_lock;
                let staged = al_source::file_index::FileIndex::new();
                staged
                    .scan_folders_in(&folders, al_symbols::index_pool::index_pool().as_deref())
                    .map(|(count, _)| (staged, count))
            })
            .await
            {
                Ok(Ok(staged)) => staged,
                Ok(Err(error)) => {
                    tracing::error!(%error, "AL syntax-only workspace source scan failed");
                    let message = format!(
                        "AL workspace initialization failed; no partial source index was published: {error}"
                    );
                    client
                        .show_message(MessageType::ERROR, message.clone())
                        .await;
                    return Err(WorkspaceInitError(message));
                }
                Err(error) => {
                    let message = format!("AL workspace source-index worker failed: {error}");
                    tracing::error!(%error, "AL workspace source-index worker failed");
                    client
                        .show_message(MessageType::ERROR, message.clone())
                        .await;
                    return Err(WorkspaceInitError(message));
                }
            };
            if session_cancelled(session) {
                return Ok(None);
            }
            if count > 0 {
                info!(count, "Scanned workspace .al files");
            }

            let staged_symbols = al_symbols::SymbolIndex::new();
            staged_symbols.load_runtime_enums();
            Ok(Some((
                None,
                StagedIndexes {
                    package_files: None,
                    staged_files,
                    staged_symbols,
                    loaded_packages: Vec::new(),
                    failures: Vec::new(),
                },
            )))
        }
    }
}

async fn reset_index_diagnostics(
    workspace: &Workspace,
    state: &diagnostics::DiagnosticPublicationState,
) {
    // A blocked send still has to register its URI. Wait for that send
    // before clearing the cache so the native fallback can withdraw it.
    let _publication = workspace.diagnostic_publication.lock().await;
    state.semantic_cache.lock().await.clear();
}

async fn publish_after_symbol_refresh(
    workspace: &Arc<Workspace>,
    client: &Client,
    state: &diagnostics::DiagnosticPublicationState,
) {
    reset_index_diagnostics(workspace, state).await;
    publish_project_diagnostics(workspace, client, state).await;
    // A second send asks the startup compiler pass to read the new packages.
    if let Some((start, _)) = &state.startup {
        start.ready.send_replace(Some(true));
    }
}

/// Publish each complete generation before waiting for any download prompt.
/// Startup already has a reserved compiler pass. Reindex needs to request one.
async fn publish_project_diagnostics(
    workspace: &Arc<Workspace>,
    client: &Client,
    diagnostic_state: &diagnostics::DiagnosticPublicationState,
) {
    let config = workspace.config.read().await;
    if config.diagnostics_scope != al_project::config::DiagnosticsScope::Project {
        return;
    }
    let reindex = diagnostic_state
        .reindex
        .upgrade()
        .filter(|_| diagnostics::project_analysis_enabled(&config));
    drop(config);
    if let Some(server) = reindex {
        server.recheck_after_reindex().await;
        return;
    }
    let published = diagnostics::publish_workspace_diagnostics_parts(
        Arc::clone(workspace),
        client.clone(),
        Arc::clone(&diagnostic_state.semantic_cache),
        Arc::clone(&diagnostic_state.published_uris),
        None,
        &diagnostic_state.session,
    )
    .await;
    if published {
        info!("Published project-scoped diagnostics generation");
    }
}

/// Ask whether to download the project's missing symbol packages and, on a
/// yes, download them and stage the symbols again. Returns whether a new
/// symbol generation is active.
async fn download_missing_symbols(
    workspace: &Arc<Workspace>,
    client: &Client,
    session: &Option<LspSessionState>,
    project: &al_project::project::AlProject,
    deps: &[al_project::project::AppDependency],
    controls: &InitControls,
) -> bool {
    let has_server = !project.server_configs.is_empty();
    let Some(source) = prompt_download_symbols(client, deps, has_server, controls, session).await
    else {
        return false;
    };
    // Resolve the whole dependency closure: a downloaded package's own
    // manifest dependencies are fetched too.
    let batch = download_dependency_closure(
        workspace,
        project,
        source,
        client,
        session.clone(),
        deps,
        None,
    )
    .await;
    if !batch.failures.is_empty() {
        client
            .show_message(
                MessageType::ERROR,
                format!(
                    "Symbol download completed with {} failure(s): {}",
                    batch.failures.len(),
                    batch.failures.join("; ")
                ),
            )
            .await;
    }
    if session_cancelled(session) || batch.paths.is_empty() {
        return false;
    }
    match refresh_current_symbol_generation(workspace, controls).await {
        Ok((loaded, total_symbols, failures)) => {
            show_package_load_failures(client, &failures).await;
            info!(
                loaded,
                total_symbols, "Published symbol packages (post-download)"
            );
            if let Some(active_project) = workspace.project.read().await.clone() {
                log_source_availability(&active_project.packages);
            }
            true
        }
        Err(error) => {
            tracing::error!(%error, "downloaded AL symbol generation rejected");
            client
                .show_message(
                    MessageType::ERROR,
                    format!(
                        "Downloaded symbol packages were not indexed; the previous complete generation remains active: {error}"
                    ),
                )
                .await;
            false
        }
    }
}

/// Discovery can finish after another initialization has selected a real
/// compiler. Hold the selection through publication, just like bridge results.
async fn refresh_offline_builtins(
    workspace: &Workspace,
    error: &al_project::errors::DiscoveryError,
) {
    let selected = workspace.toolchain.read().await;
    if selected.is_some() {
        return;
    }
    if !matches!(
        error,
        al_project::errors::DiscoveryError::AlToolNotInstalled { .. }
    ) {
        // Reindex could no longer inspect a previously empty tool store.
        // Replace both offline indexes atomically with an unversioned cache.
        crate::semantic::set_builtins(workspace, Vec::new(), "");
        return;
    }
    if workspace
        .builtins
        .read()
        .is_ok_and(|types| !types.is_empty())
    {
        return;
    }
    if let Some((version, types)) = crate::semantic::cache::offline_builtins() {
        info!(%version, count = types.len(), "Loaded offline built-in types");
        crate::semantic::set_builtins(workspace, types, &version);
    }
}

/// Load built-ins from the cache or a matching bundled catalog and error codes from disk.
///
/// Extracted from `AlServer::load_caches_from_disk` to be callable from the background init task.
async fn load_caches_from_disk(
    workspace: &Workspace,
    version: &str,
) -> Result<(), WorkspaceInitError> {
    let (needs_builtins, poisoned_builtins) = match workspace.builtins.read() {
        Ok(builtins) => (builtins.is_empty(), false),
        Err(_) => (true, true),
    };
    if needs_builtins {
        if let Some(cached) = crate::semantic::cache::read_builtins(version) {
            info!(
                count = cached.len(),
                "Loaded built-in types without starting the compiler"
            );
            crate::semantic::set_builtins(workspace, cached, version);
        } else if poisoned_builtins {
            return Err(WorkspaceInitError(
                "built-in type catalog is poisoned and no complete disk-cache payload is available"
                    .to_string(),
            ));
        }
    }
    if workspace.error_codes.is_empty() {
        if let Some(cached) = crate::semantic::cache::read_error_codes(version) {
            info!(count = cached.len(), "Loaded error codes from disk cache");
            for ec in cached {
                workspace.error_codes.insert(ec.code.clone(), ec);
            }
        }
    }
    Ok(())
}

async fn publish_complete_generation(
    workspace: &Workspace,
    controls: &InitControls,
    revision: u64,
    indexes: StagedIndexes,
    project: Option<al_project::project::AlProject>,
) -> Option<Vec<al_symbols::model::SymbolPackage>> {
    let _publication = workspace.generation_lock.write().await;
    if !controls.scan_is_current(revision) {
        return None;
    }
    let StagedIndexes {
        package_files,
        staged_files,
        staged_symbols,
        loaded_packages,
        failures,
    } = indexes;
    // The project guard is taken before the first index swap, so the mutation
    // sequence below contains no await point. `al.reindex` aborts any previous
    // reindex task, and an await between swapping the file and symbol indexes
    // and swapping the project left the two disagreeing, with the revision
    // never bumped: every optimistic publisher then concluded nothing had
    // changed and `require_project_root` handed out the old root against the
    // new file index.
    let mut published_project = workspace.project.write().await;
    for uri in workspace.documents.open_uris() {
        let (Ok(path), Some(text)) = (uri.to_file_path(), workspace.documents.get_text_arc(&uri))
        else {
            continue;
        };
        if al_workspace::is_virtual_package_file(&path) {
            continue;
        }
        // The staged workspace and the open tab must switch branches of
        // #if together. Reparse unsaved overlays with the new app settings.
        if !staged_files.holds_text(&path, &text) {
            staged_files.add_file(path.clone(), Arc::unwrap_or_clone(text));
        }
        al_workspace::reuse_indexed_parse(workspace, &staged_files, &uri, &path);
    }

    workspace.file_index.replace_with(staged_files);
    workspace.symbols.replace_with(&staged_symbols);
    *published_project = project;
    set_package_info(workspace, &loaded_packages, failures);
    finish_index_publication(workspace);
    controls.record_primary_packages(workspace, package_files);
    controls.rediscovery_pending.store(false, Ordering::Release);
    Some(loaded_packages)
}

fn finish_index_publication(workspace: &Workspace) {
    // A rescan can discover changes the watcher missed. Invalidate the
    // compiler's disk view together with the new files and packages.
    al_semantic::bridge::note_disk_change();
    workspace.invalidate_insight_graph();
    workspace.mark_package_generation_changed();
    workspace
        .generation_revision
        .fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Show one warning per symbol package the lenient loader skipped.
pub(crate) async fn show_package_load_failures(
    client: &Client,
    failures: &[al_symbols::PackageLoadFailure],
) {
    for failure in failures {
        tracing::warn!(
            path = %failure.path.display(),
            message = %failure.message,
            "skipping unreadable symbol package"
        );
        client
            .show_message(
                MessageType::WARNING,
                format!(
                    "AL symbol package {} was skipped: {}",
                    failure.path.display(),
                    failure.message
                ),
            )
            .await;
    }
}

/// Stage and publish the project's packages. Returns the loaded package
/// count, the symbol count and the packages that could not be read.
pub(crate) async fn refresh_current_symbol_generation(
    workspace: &Workspace,
    controls: &InitControls,
) -> Result<(usize, usize, Vec<al_symbols::PackageLoadFailure>), String> {
    loop {
        let generation = workspace.generation_lock.read().await;
        // Keyed on the package revision, not the source revision: staging
        // re-reads every `.app` in the cache, which takes seconds on a real
        // project, and a retry keyed on `generation_revision` restarted on
        // every keystroke and never published.
        let revision = workspace.package_revision();
        let project = workspace.project.read().await.clone();
        let config = workspace.config.read().await.clone();
        let Some(mut project) = project else {
            return Err("the AL project was closed".to_string());
        };
        // Staging may parse many packages. The revision check below makes the
        // snapshot optimistic, so holding the generation read lock throughout
        // that blocking work would only freeze document mutations needlessly.
        drop(generation);

        let staged = tokio::task::spawn_blocking(move || {
            project
                .apply_symbol_settings(&config)
                .map_err(|error| error.to_string())?;
            let files = package_files(&project.packages);
            let symbols = al_symbols::SymbolIndex::new();
            let cache = al_symbols::cache::SymbolCache::default_location();
            let (loaded, failures) =
                symbols.load_packages_cached_lenient(&project.packages, &cache);
            symbols.load_runtime_enums();
            Ok::<_, String>((project, symbols, loaded, failures, files))
        })
        .await;

        let (mut project, symbols, loaded, failures, files) = match staged {
            Ok(Ok(staged)) => staged,
            Ok(Err(error)) => return Err(error),
            Err(error) => return Err(format!("package-index worker failed: {error}")),
        };

        let publication = workspace.generation_lock.write().await;
        if workspace.package_revision() != revision {
            drop(publication);
            continue;
        }
        // As in `publish_complete_generation`: no await between the first swap
        // and the revision bump.
        let mut published_project = workspace.project.write().await;
        keep_published_project_files(&mut project, published_project.as_ref());
        workspace.symbols.replace_with(&symbols);
        *published_project = Some(project);
        set_package_info(workspace, &loaded, failures.clone());
        finish_index_publication(workspace);
        controls.record_primary_packages(workspace, files);
        let counts = (loaded.len(), workspace.symbols.len(), failures);
        drop(publication);
        return Ok(counts);
    }
}

/// Give a project staged from an older copy the manifest and debug
/// configuration of the published one. Package staging takes seconds, and
/// [`al_workspace::refresh_manifest_files`] may read `app.json` again in that
/// time. The daemon's package refresh keeps them the same way.
pub(crate) fn keep_published_project_files(
    staged: &mut al_project::project::AlProject,
    published: Option<&al_project::project::AlProject>,
) {
    let Some(published) = published.filter(|published| published.root == staged.root) else {
        return;
    };
    staged.app_json = published.app_json.clone();
    staged.server_configs = published.server_configs.clone();
    staged.launch_config_error = published.launch_config_error.clone();
}

/// How many *transitive* dependency waves are resolved after the direct
/// `app.json` dependencies.
///
/// Microsoft's extension fetches a dependency's own dependencies recursively.
/// Real BC dependency chains are shallow (an app on top of a library on top of
/// Base Application), so this cap only exists to bound a cyclic or hostile
/// manifest graph; the visited set already prevents re-fetching.
pub(crate) const MAX_TRANSITIVE_DEPENDENCY_DEPTH: usize = 8;

/// Read `.app` manifests, skipping (with a warning) the ones that cannot be
/// read. A single unreadable package must not stop transitive resolution.
pub(crate) fn read_manifests(paths: &[PathBuf]) -> Vec<al_symbols::manifest::NavxManifest> {
    paths
        .iter()
        .filter_map(
            |path| match al_symbols::app_reader::read_app_manifest_file(path) {
                Ok(manifest) => Some(manifest),
                Err(error) => {
                    warn!(
                        package = %path.display(),
                        %error,
                        "Could not read package manifest for transitive dependency resolution"
                    );
                    None
                }
            },
        )
        .collect()
}

/// The next wave of dependencies to download.
///
/// `.app` manifests declare their own dependencies (`NavxManifest.dependencies`).
/// Those were parsed but never resolved, so a dependency's dependencies stayed
/// missing and their symbols never appeared. Returns the declared dependencies
/// of `downloaded` that are neither already `visited` nor satisfied by an
/// `available` package, and records them in `visited`.
pub(crate) fn next_transitive_dependencies(
    downloaded: &[al_symbols::manifest::NavxManifest],
    available: &[al_symbols::manifest::NavxManifest],
    visited: &mut std::collections::HashSet<String>,
) -> Vec<al_project::project::AppDependency> {
    let mut next = Vec::new();
    for manifest in downloaded {
        for dependency in &manifest.dependencies {
            let key = dependency.app_id.to_lowercase();
            if visited.contains(&key) {
                continue;
            }
            let satisfied = available.iter().any(|candidate| {
                candidate.app_id.eq_ignore_ascii_case(&dependency.app_id)
                    && al_symbols::model::version_at_least(
                        &candidate.version,
                        &dependency.min_version,
                    )
            });
            if satisfied {
                visited.insert(key);
                continue;
            }
            visited.insert(key);
            next.push(al_project::project::AppDependency {
                id: dependency.app_id.clone(),
                name: dependency.name.clone(),
                publisher: dependency.publisher.clone(),
                version: dependency.min_version.clone(),
            });
        }
    }
    next
}

/// Why symbols may not be downloaded into `dest`, or `None` when they may.
///
/// Packages are renamed into `dest`. A `.alpackages` the repository ships as a
/// link out of the project makes that a write outside it. The daemon's
/// `downloadSymbols` and the language server's download both ask this, so
/// they refuse the same folder with the same words.
pub(crate) fn refuse_symbol_download_into(project_root: &Path, dest: &Path) -> Option<String> {
    al_project::trust::escapes_untrusted_project(project_root, dest).then(|| {
        format!(
            "Refusing to download symbols into {}: it is inside this project but resolves \
             outside it through a symbolic link, and the project is not trusted. To read the \
             configuration and decide, the user runs this in a terminal: {} --show {}",
            al_project::trust::one_line(&dest.display().to_string()),
            al_project::trust::TRUST_COMMAND,
            al_project::trust::one_line(&project_root.display().to_string())
        )
    })
}

/// Download `direct` and then, recursively, whatever those packages themselves
/// depend on — bounded by [`MAX_TRANSITIVE_DEPENDENCY_DEPTH`] and a visited set.
///
/// Every package goes into `project.packages_dir`, the folder discovery reads,
/// whichever the source.
async fn download_dependency_closure(
    workspace: &al_workspace::Workspace,
    project: &al_project::project::AlProject,
    source: DownloadSource,
    client: &tower_lsp::Client,
    session: Option<LspSessionState>,
    direct: &[al_project::project::AppDependency],
    requested_config: Option<&str>,
) -> DownloadBatch {
    let end = tokio::time::Instant::now() + al_symbols::DOWNLOAD_LIMIT;
    let waves = download_waves(
        workspace,
        project,
        source,
        client,
        session.clone(),
        direct,
        requested_config,
    );
    let cancelled = async {
        match session {
            Some(session) => session.until_cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => DownloadBatch::default(),
        result = al_symbols::within_download_deadline(end, waves) =>
            result.unwrap_or_else(|error| DownloadBatch { failures: vec![error.to_string()], ..Default::default() }),
    }
}

async fn download_waves(
    workspace: &al_workspace::Workspace,
    project: &al_project::project::AlProject,
    source: DownloadSource,
    client: &tower_lsp::Client,
    session: Option<LspSessionState>,
    direct: &[al_project::project::AppDependency],
    requested_config: Option<&str>,
) -> DownloadBatch {
    let mut visited: std::collections::HashSet<String> = direct
        .iter()
        .map(|dependency| dependency.id.to_lowercase())
        .collect();
    let mut queue = direct.to_vec();
    let mut batch = DownloadBatch::default();
    let dest = project.packages_dir.as_path();
    if let Some(refusal) = refuse_symbol_download_into(&project.root, dest) {
        batch.failures.push(refusal);
        return batch;
    }

    for wave in 0..=MAX_TRANSITIVE_DEPENDENCY_DEPTH {
        if queue.is_empty() {
            break;
        }
        if wave > 0 {
            info!(
                wave,
                count = queue.len(),
                "Resolving transitive symbol dependencies"
            );
        }
        let round = match source {
            DownloadSource::Server => {
                download_symbols_from_server(
                    project,
                    &queue,
                    dest,
                    client,
                    session.clone(),
                    requested_config,
                )
                .await
            }
            DownloadSource::NuGet => download_packages_nuget(workspace, &queue, dest).await,
        };
        batch.failures.extend(round.failures);
        if round.paths.is_empty() {
            break;
        }
        if wave == MAX_TRANSITIVE_DEPENDENCY_DEPTH {
            batch.paths.extend(round.paths);
            warn!(
                depth = MAX_TRANSITIVE_DEPENDENCY_DEPTH,
                "Transitive dependency resolution stopped at the depth cap"
            );
            break;
        }
        let downloaded_manifests = read_manifests(&round.paths);
        batch.paths.extend(round.paths);
        let mut available_paths = project.packages.clone();
        available_paths.extend(batch.paths.iter().cloned());
        let available = read_manifests(&available_paths);
        queue = next_transitive_dependencies(&downloaded_manifests, &available, &mut visited);
    }

    batch
}

fn missing_dependencies(
    dependencies: &[al_project::project::AppDependency],
    packages: &[al_symbols::model::SymbolPackage],
) -> Vec<al_project::project::AppDependency> {
    dependencies
        .iter()
        .filter(|dependency| {
            !packages
                .iter()
                .any(|package| package.satisfies_dependency(dependency))
        })
        .cloned()
        .collect()
}

fn set_package_info(
    workspace: &Workspace,
    packages: &[al_symbols::model::SymbolPackage],
    failures: Vec<al_symbols::PackageLoadFailure>,
) {
    let info = packages
        .iter()
        .map(al_workspace::PackageInfo::from)
        .collect();
    workspace.replace_package_info(info, failures);
}

fn missing_dependencies_in_paths(
    dependencies: &[al_project::project::AppDependency],
    package_paths: &[PathBuf],
) -> Result<Vec<al_project::project::AppDependency>, String> {
    let mut manifests = Vec::with_capacity(package_paths.len());
    let mut failures = Vec::new();
    for path in package_paths {
        match al_symbols::app_reader::read_app_manifest_file(path) {
            Ok(manifest) => manifests.push(manifest),
            Err(error) => failures.push(format!("'{}': {error}", path.display())),
        }
    }
    if !failures.is_empty() {
        return Err(format!(
            "{} configured package manifest(s) could not be read: {}",
            failures.len(),
            failures.join("; ")
        ));
    }

    Ok(dependencies
        .iter()
        .filter(|dependency| {
            !manifests.iter().any(|manifest| {
                manifest.app_id.eq_ignore_ascii_case(&dependency.id)
                    && al_symbols::model::version_at_least(&manifest.version, &dependency.version)
            })
        })
        .cloned()
        .collect())
}

/// Log which loaded packages lack `.al` source files.
/// Outlines are always generated from symbol metadata — no user prompt needed.
fn log_source_availability(packages: &[PathBuf]) {
    let mut no_source = Vec::new();
    for path in packages {
        match al_symbols::virtual_file::app_has_source(path) {
            Ok(true) => {}
            Ok(false) => {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown");
                no_source.push(stem.to_string());
            }
            Err(error) => {
                warn!(
                    package = %path.display(),
                    %error,
                    "Could not inspect package source availability"
                );
            }
        }
    }

    if !no_source.is_empty() {
        info!(
            packages = ?no_source,
            "Packages without embedded source — outlines will be rendered from symbol metadata"
        );
    }
}

fn missing_symbol_prompt(deps: &[al_project::project::AppDependency]) -> String {
    use al_project::trust::one_line;

    let mut message = format!(
        "AL project has {} missing symbol package{}.",
        deps.len(),
        if deps.len() == 1 { "" } else { "s" }
    );
    if let Some(first) = deps.first() {
        if !first.name.trim().is_empty() && !first.version.trim().is_empty() {
            message.push_str(&format!(
                " app.json requests {} {}.",
                one_line(&first.name),
                one_line(&first.version)
            ));
        }
    }
    message.push_str(" Download now?");
    message
}

/// Prompt the user to choose a download source via `window/showMessageRequest`.
///
/// Returns `Some(source)` if the user picks an option, `None` if dismissed.
async fn prompt_download_symbols(
    client: &tower_lsp::Client,
    deps: &[al_project::project::AppDependency],
    has_server_config: bool,
    controls: &InitControls,
    session: &Option<LspSessionState>,
) -> Option<DownloadSource> {
    let permit = Arc::clone(&controls.download_prompt)
        .try_lock_owned()
        .ok()?;
    let message = missing_symbol_prompt(deps);

    let mut actions = Vec::new();
    if has_server_config {
        actions.push(MessageActionItem {
            title: "From Server".to_string(),
            properties: Default::default(),
        });
    }
    actions.push(MessageActionItem {
        title: "From NuGet".to_string(),
        properties: Default::default(),
    });

    let editor = client.clone();
    let reply = super::cancel::editor_request(async move {
        let _permit = permit;
        editor
            .show_message_request(MessageType::INFO, message, Some(actions))
            .await
    })
    .await;
    if session_cancelled(session) {
        return None;
    }
    match reply {
        Ok(Some(action)) if action.title == "From Server" => {
            info!("User chose to download from BC server");
            Some(DownloadSource::Server)
        }
        Ok(Some(action)) if action.title == "From NuGet" => {
            info!("User chose to download from NuGet");
            Some(DownloadSource::NuGet)
        }
        Ok(_) => {
            info!("User dismissed symbol download prompt");
            None
        }
        Err(e) => {
            // The LSP client returned an error for window/showMessageRequest.
            // Surface this to the user via window/showMessage so they know an
            // automatic decision is being made on their behalf, then fall
            // back to NuGet (the safer default for clients without the
            // request-style prompt).
            warn!(error = %e, "showMessageRequest failed, falling back to NuGet");
            client
                .show_message(
                    MessageType::WARNING,
                    "Could not show symbol-source prompt — falling back to NuGet. \
                     Set al.symbolSource explicitly to silence this warning.",
                )
                .await;
            Some(DownloadSource::NuGet)
        }
    }
}

/// Download symbols from a running BC instance defined in launch.json.
///
/// `requested_config` names one of the project's launch configurations; with
/// no name the project's first entry is used. Either way the chosen
/// configuration is named in the log and in the messages the user sees, so a
/// project listing Sandbox and Production never downloads from one of them
/// silently. Returns downloaded .app file paths.
async fn download_symbols_from_server(
    project: &al_project::project::AlProject,
    deps: &[al_project::project::AppDependency],
    dest: &Path,
    lsp_client: &tower_lsp::Client,
    session: Option<LspSessionState>,
    requested_config: Option<&str>,
) -> DownloadBatch {
    let configs = &project.server_configs;
    if configs.is_empty() {
        return DownloadBatch {
            paths: Vec::new(),
            failures: vec![
                "no BC server configuration exists in .zed/debug.json or .vscode/launch.json"
                    .to_string(),
            ],
        };
    }

    let config = match al_bc::launch::pick_config(configs, requested_config) {
        Ok(config) => config,
        Err(error) => {
            return DownloadBatch {
                paths: Vec::new(),
                failures: vec![error],
            };
        }
    };
    // The launch configuration ships in the repository, and this download
    // presents the user's Business Central credential to the server it names.
    let authorization = match al_project::trust::authorize_cached_credential(
        &project.root,
        &al_project::trust::BcTarget::from_launch(config),
        match config.authentication {
            al_bc::launch::AuthMethod::AAD => al_project::trust::CredentialKind::Bearer,
            _ => al_project::trust::CredentialKind::Basic,
        },
        al_project::trust::TargetSource::Repository,
    ) {
        Ok(authorization) => authorization,
        Err(error) => {
            return DownloadBatch {
                paths: Vec::new(),
                failures: vec![error],
            };
        }
    };
    info!(
        config = %config.name,
        server = %config.display_name(),
        deps = deps.len(),
        "Downloading symbols from BC server"
    );

    // Wire auth messages to LSP showMessage so the user sees device code prompts
    let lsp = lsp_client.clone();
    let message_sink: al_symbols::bc_server::MessageSink = std::sync::Arc::new(move |msg| {
        if session_cancelled(&session) {
            return;
        }
        let c = lsp.clone();
        let session = session.clone();
        let m = msg.to_string();
        tokio::spawn(async move {
            if !session_cancelled(&session) {
                c.show_message(tower_lsp::lsp_types::MessageType::INFO, m)
                    .await;
            }
        });
    });
    let auth = match config.authentication {
        al_bc::launch::AuthMethod::Windows => al_symbols::bc_server::AuthMethod::Windows,
        al_bc::launch::AuthMethod::UserPassword => al_symbols::bc_server::AuthMethod::UserPassword,
        al_bc::launch::AuthMethod::AAD => al_symbols::bc_server::AuthMethod::AAD,
    };
    // Same rule as symbols_auth::effective_insecure_tls. That helper is private
    // to the daemon module, so the rule is written out here.
    let insecure_tls = config.accept_invalid_certs && authorization.may_accept_invalid_certs;
    let client = match al_symbols::bc_server::BcServerClient::new(
        auth,
        config.tenant.clone(),
        message_sink,
        insecure_tls,
    )
    .and_then(|c| {
        let settings =
            al_symbols::oauth::AuthSettings::for_launch(Some(&project.root), &config.debug_args)
                .map_err(al_symbols::bc_server::BcServerError::OAuth)?;
        Ok(c.with_auth_settings(settings))
    }) {
        Ok(c) => c,
        Err(e) => {
            return DownloadBatch {
                paths: Vec::new(),
                failures: vec![format!("cannot create BC server HTTP client: {e}")],
            };
        }
    };
    // al_project::project::AppDependency is re-exported from al_symbols — clone directly.
    let mut batch = DownloadBatch::default();
    let mut url_deps = Vec::new();
    for dep in deps {
        match config.dev_packages_url(dep) {
            Some(url) => url_deps.push((url, dep.clone())),
            None => batch.failures.push(format!(
                "{}: launch configuration cannot construct a BC dev-packages URL",
                dep.name
            )),
        }
    }
    let results = client.download_all(&url_deps, dest).await;

    // `results` is parallel to `url_deps` (not `deps`): some dependencies are
    // filtered out above when they lack a dev_packages_url, so indexing into
    // `deps[i]` would be out of bounds. Pair each result with its originating
    // dependency from `url_deps` instead.
    for ((_, dep), result) in url_deps.iter().zip(results) {
        match result {
            Ok(path) => {
                info!(
                    package = %dep.name,
                    path = %path.display(),
                    "Downloaded from BC server"
                );
                batch.paths.push(path);
            }
            Err(e) => {
                warn!(
                    package = %dep.name,
                    error = %e.log_text(),
                    "Failed to download from BC server"
                );
                batch.failures.push(format!("{}: {e}", dep.name));
            }
        }
    }

    batch
}

/// Convert the global NuGet feed list to the symbol-loader type.
///
/// Called from both the LSP workspace initializer and the daemon download dispatcher
/// so the mapping is defined exactly once.
pub(crate) fn map_nuget_feeds(
    feeds: &[al_project::project::NuGetFeed],
) -> Vec<al_symbols::nuget::NuGetFeed> {
    feeds
        .iter()
        .map(|f| al_symbols::nuget::NuGetFeed {
            index_url: f.index_url.clone(),
            microsoft_source: f.microsoft_source,
        })
        .collect()
}

/// Resolve the EFFECTIVE NuGet feed list from user config + built-in defaults
/// Custom feeds (`al.nugetFeeds`) are tried
/// first; the public Microsoft feeds (`al_project::project::nuget_feeds`)
/// are appended unless `al.useOnlyCustomFeeds` is set.
///
/// A feed that is neither https nor http to loopback is dropped here, named in
/// the log, so the configured list and the list the client is given agree. The
/// client refuses the same URLs again.
pub(crate) fn effective_nuget_feeds(
    config: &al_project::config::AlConfig,
) -> Vec<al_project::project::NuGetFeed> {
    let mut feeds: Vec<al_project::project::NuGetFeed> = config
        .nuget_feeds
        .iter()
        .filter(|feed| {
            let acceptable = al_symbols::nuget::is_acceptable_feed_url(&feed.url);
            if !acceptable {
                warn!(
                    feed = %feed.name,
                    url = %al_bc::launch::url_for_log(&feed.url),
                    "Ignoring a NuGet feed that is neither https nor http to loopback"
                );
            }
            acceptable
        })
        .map(|f| al_project::project::NuGetFeed {
            name: f.name.clone(),
            index_url: f.url.clone(),
            microsoft_source: false,
        })
        .collect();
    if !config.use_only_custom_feeds {
        feeds.extend(al_project::project::nuget_feeds());
    }
    feeds
}

/// Give the packages already in `dest` their AL source, where Microsoft
/// publishes the same build with it. See `al_symbols::source_upgrade`.
pub(crate) async fn add_source_to_present_packages(
    workspace: &al_workspace::Workspace,
    project_root: &Path,
    packages: &[PathBuf],
    dest: &Path,
) -> Vec<al_symbols::source_upgrade::SourceUpgrade> {
    if refuse_symbol_download_into(project_root, dest).is_some() {
        return Vec::new();
    }
    let (feeds, country) = {
        let cfg = workspace.config.read().await;
        (
            map_nuget_feeds(&effective_nuget_feeds(&cfg)),
            cfg.symbols_country_region.clone(),
        )
    };
    let upgrades = match al_symbols::nuget::NuGetClient::new(feeds) {
        Ok(client) => {
            let client = client.with_country(country);
            client.add_source(packages, dest).await
        }
        Err(error) => {
            warn!(%error, "Cannot look for AL source: no usable NuGet feed");
            Vec::new()
        }
    };
    for upgrade in &upgrades {
        match &upgrade.result {
            Ok(()) => info!(package = %upgrade.name, "Package now holds AL source"),
            Err(reason) => {
                info!(package = %upgrade.name, %reason, "Package keeps declarations only")
            }
        }
    }
    upgrades
}

/// Download symbol packages from NuGet into the project's .alpackages directory.
///
/// Returns paths to successfully downloaded .app files.
async fn download_packages_nuget(
    workspace: &al_workspace::Workspace,
    deps: &[al_project::project::AppDependency],
    dest: &Path,
) -> DownloadBatch {
    info!(
        count = deps.len(),
        dest = %dest.display(),
        "Downloading symbol packages from NuGet"
    );

    // al_project::project::AppDependency is re-exported from al_symbols — pass directly.
    // honor al.nugetFeeds / al.useOnlyCustomFeeds / al.symbolsCountryRegion.
    let (feeds, country) = {
        let cfg = workspace.config.read().await;
        (
            map_nuget_feeds(&effective_nuget_feeds(&cfg)),
            cfg.symbols_country_region.clone(),
        )
    };

    let client = match al_symbols::nuget::NuGetClient::new(feeds) {
        Ok(client) => client.with_country(country),
        Err(error) => {
            return DownloadBatch {
                paths: Vec::new(),
                failures: deps
                    .iter()
                    .map(|dependency| {
                        format!(
                            "{}: could not initialize NuGet client: {error}",
                            dependency.name
                        )
                    })
                    .collect(),
            };
        }
    };
    let results = client.download_all(deps, dest).await;

    let mut batch = DownloadBatch::default();
    for (i, result) in results.into_iter().enumerate() {
        match result {
            Ok(path) => {
                info!(
                    package = %deps[i].name,
                    path = %path.display(),
                    "Downloaded symbol package from NuGet"
                );
                batch.paths.push(path);
            }
            Err(e) => {
                warn!(
                    package = %deps[i].name,
                    error = %e.log_text(),
                    "Failed to download symbol package from NuGet"
                );
                batch.failures.push(format!("{}: {e}", deps[i].name));
            }
        }
    }

    batch
}

/// Handle the `al.downloadSymbols*` commands.
///
/// Downloads symbols from the specified source and reloads the symbol index.
pub(crate) async fn download_symbols_command(
    server: &AlServer,
    source: DownloadSource,
    requested_config: Option<&str>,
) {
    let generation = server.workspace.generation_lock.read().await;
    let project = server.workspace.project.read().await.clone();
    let Some(project) = project else {
        drop(generation);
        warn!("No AL project found — cannot download symbols");
        server
            .client
            .show_message(MessageType::WARNING, "No AL project found")
            .await;
        return;
    };
    // Package inventory and downloads operate on this immutable project
    // snapshot. Do not block editor writes while filesystem/network work runs.
    drop(generation);

    let all_dependencies = project.all_dependencies();
    let indexed_paths = project.packages.clone();
    let deps = match tokio::task::spawn_blocking(move || {
        missing_dependencies_in_paths(&all_dependencies, &indexed_paths)
    })
    .await
    {
        Ok(Ok(deps)) => deps,
        Ok(Err(error)) => {
            tracing::error!(%error, "existing symbol package inventory is invalid");
            server
                .client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot determine missing symbols: {error}"),
                )
                .await;
            return;
        }
        Err(error) => {
            tracing::error!(%error, "symbol inventory worker failed");
            server
                .client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot determine missing symbols because the inventory worker failed: {error}"),
                )
                .await;
            return;
        }
    };
    // Before the early return: a project with every package present is the one
    // that would otherwise never get the source.
    let with_source = match source {
        DownloadSource::NuGet => add_source_to_present_packages(
            &server.workspace,
            &project.root,
            &project.packages,
            &project.packages_dir,
        )
        .await
        .iter()
        .filter(|upgrade| upgrade.result.is_ok())
        .count(),
        DownloadSource::Server => 0,
    };
    if server.session.is_cancelled() {
        return;
    }
    if deps.is_empty() && with_source == 0 {
        info!("All symbol dependencies are already satisfied");
        server
            .client
            .show_message(
                MessageType::INFO,
                "All symbol dependencies are already satisfied",
            )
            .await;
        return;
    }

    let source_name = source.display_name();

    if !deps.is_empty() {
        server
            .client
            .show_message(
                MessageType::INFO,
                format!(
                    "Downloading {} symbol packages from {}...",
                    deps.len(),
                    source_name
                ),
            )
            .await;
    }

    let batch = download_dependency_closure(
        &server.workspace,
        &project,
        source,
        &server.client,
        Some(server.session.clone()),
        &deps,
        requested_config,
    )
    .await;
    if server.session.is_cancelled() {
        return;
    }
    if !batch.failures.is_empty() {
        server
            .client
            .show_message(
                MessageType::ERROR,
                format!(
                    "{} symbol download failure(s): {}",
                    batch.failures.len(),
                    batch.failures.join("; ")
                ),
            )
            .await;
    }
    let packages = batch.paths;

    if packages.is_empty() && with_source == 0 {
        server
            .client
            .show_message(
                MessageType::WARNING,
                format!("Failed to download symbol packages from {}", source_name),
            )
            .await;
        return;
    }

    let (loaded_count, symbol_count) = match refresh_current_symbol_generation(
        &server.workspace,
        &server.init_controls,
    )
    .await
    {
        Ok((loaded, symbols, failures)) => {
            show_package_load_failures(&server.client, &failures).await;
            (loaded, symbols)
        }
        Err(error) => {
            tracing::error!(%error, "downloaded symbol generation rejected");
            server
                    .client
                    .show_message(
                        MessageType::ERROR,
                        format!(
                            "Downloaded packages were not indexed; the previous complete generation remains active: {error}"
                        ),
                    )
                    .await;
            return;
        }
    };

    info!(
        loaded = loaded_count,
        total_symbols = symbol_count,
        source = source_name,
        "Published downloaded symbol generation"
    );

    server
        .client
        .show_message(
            MessageType::INFO,
            if with_source > 0 {
                format!(
                    "Downloaded {} packages from {source_name} and added AL source to {with_source} \
                     ({symbol_count} symbols)",
                    packages.len()
                )
            } else {
                format!(
                    "Downloaded {loaded_count} packages from {source_name} ({symbol_count} symbols)"
                )
            },
        )
        .await;
}

/// Handle workspace/symbol request.
///
/// Package symbols (from .app NuGet packages) are intentionally excluded — like
/// VS Code, this feature returns only the user's project files. Package symbols
/// are accessible via completion, hover, and go-to-definition.
pub(crate) fn handle_workspace_symbol(
    workspace: &al_workspace::Workspace,
    query: &str,
) -> Option<Vec<SymbolInformation>> {
    // Use the shared search implementation, which reads cached object data
    // instead of reparsing files on every request.
    const MAX_LSP_SYMBOLS: usize = 10_000;
    let ws_results =
        al_analysis::queries::search::workspace_search(workspace, query, MAX_LSP_SYMBOLS);

    let mut results = Vec::new();

    // Top-level objects (table, page, codeunit, etc.)
    for r in ws_results {
        if let Some(file_text_entry) = workspace.file_index.files.get(&r.file_path) {
            if let Ok(file_uri) = Url::from_file_path(&r.file_path) {
                // `SymbolInformation::deprecated` is deprecated, but the
                // struct literal has to name it.
                #[allow(deprecated)]
                results.push(SymbolInformation {
                    name: r.info.name.clone(),
                    kind: SymbolKind::OBJECT,
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: file_uri,
                        range: crate::syntax_lsp::ts_range_to_lsp(
                            &r.info.range,
                            file_text_entry.value().as_bytes(),
                        ),
                    },
                    container_name: Some(r.info.kind.clone()),
                });
            }
        }
    }

    // Child symbols: procedures, triggers, events.
    let remaining = MAX_LSP_SYMBOLS.saturating_sub(results.len());
    if remaining > 0 {
        let child_results =
            al_analysis::queries::search::workspace_search_children(workspace, query, remaining);
        for r in child_results {
            if let Ok(file_uri) = Url::from_file_path(&r.file_path) {
                // `SymbolInformation::deprecated` is deprecated, but the
                // struct literal has to name it.
                #[allow(deprecated)]
                results.push(SymbolInformation {
                    name: r.name,
                    kind: r.kind.into(),
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: file_uri,
                        range: r.range.into(),
                    },
                    container_name: if r.container_name.is_empty() {
                        None
                    } else {
                        Some(r.container_name)
                    },
                });
            }
        }
    }

    if results.is_empty() {
        None
    } else {
        Some(results)
    }
}

/// Offer to write the recommended settings, and remember that it was offered.
async fn offer_settings(client: &Client, session: &Option<LspSessionState>) {
    if session_cancelled(session) {
        return;
    }
    let response = client
        .show_message_request(
            MessageType::INFO,
            "Apply recommended AL development settings? (Updates Zed settings.json)".to_string(),
            Some(vec![
                MessageActionItem {
                    title: "Yes".to_string(),
                    properties: Default::default(),
                },
                MessageActionItem {
                    title: "No".to_string(),
                    properties: Default::default(),
                },
            ]),
        )
        .await;
    // The request did not reach the user, so the prompt comes back next time.
    let Ok(response) = response else {
        return;
    };
    if response.is_some_and(|action| action.title == "Yes") {
        if session_cancelled(session) {
            return;
        }
        match tokio::task::spawn_blocking(apply_recommended_settings).await {
            Ok(Ok(applied)) => {
                client
                    .show_message(MessageType::INFO, applied_settings_message(&applied))
                    .await;
            }
            Ok(Err(e)) => {
                client
                    .show_message(
                        MessageType::WARNING,
                        format!("Failed to apply settings: {e}"),
                    )
                    .await;
            }
            Err(e) => {
                tracing::warn!("Settings task panicked: {e}");
            }
        }
    }
    // Mark as shown once the user answered Yes or No or dismissed the
    // notification, which also declines it. The sentinel is written on the
    // blocking pool and awaited, so a runtime shutdown mid-write is logged.
    // The user would otherwise see the prompt again on next launch.
    if let Err(e) = tokio::task::spawn_blocking(record_settings_prompt_shown).await {
        tracing::warn!("settings prompt sentinel write task did not complete: {e}");
    }
}

/// Say once per user that the server PATH lacks `al-explorer`. The doctor
/// report repeats the check at any time.
async fn offer_doctor(
    workspace: &Arc<Workspace>,
    client: &Client,
    session: &Option<LspSessionState>,
) {
    use crate::server::first_check;
    let Some(marker) = explorer_notice_marker().filter(|marker| !marker.exists()) else {
        return;
    };
    if first_check::find_explorer().is_some()
        || session_cancelled(session)
        || !first_check::claim_notice(&marker)
    {
        return;
    }
    // A message with a button, because Zed takes one without after five seconds.
    let answer = client
        .show_message_request(
            MessageType::INFO,
            first_check::missing_explorer_notice(),
            Some(vec![MessageActionItem {
                title: first_check::DOCTOR.to_string(),
                properties: Default::default(),
            }]),
        )
        .await;
    if matches!(answer, Ok(Some(_))) && !session_cancelled(session) {
        if let Err(error) = crate::server::commands::doctor(Arc::clone(workspace), client).await {
            client.show_message(MessageType::ERROR, error).await;
        }
    }
}

/// The file that records the notice. Unit tests have none, because what is on
/// `PATH` depends on the machine.
fn explorer_notice_marker() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(sentinel_path()?.with_file_name(".explorer-notice-shown"))
}

/// Check whether the settings prompt has already been shown (persistent sentinel).
fn settings_prompt_shown() -> bool {
    sentinel_path().map(|p| p.exists()).unwrap_or(false)
}

/// Create the parent directory of `path` (if any), so a subsequent file write
/// can succeed. Returns the underlying `create_dir_all` result so each caller
/// keeps its own error-handling policy (warn-and-skip vs. `?`-propagation).
fn ensure_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
    } else {
        Ok(())
    }
}

fn mark_settings_prompt_shown() {
    if let Some(path) = sentinel_path() {
        if let Err(e) = ensure_parent_dir(&path) {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "failed to create settings-sentinel parent dir"
            );
            return;
        }
        if let Err(e) = std::fs::write(&path, b"") {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "failed to write settings-sentinel file"
            );
        }
    }
}

/// Whether `initialize_workspace` offers the settings prompt. Unit tests read
/// their own sentinel, so the answer does not depend on the machine.
#[cfg(not(test))]
fn settings_prompt_needed() -> bool {
    !settings_prompt_shown() && !zed_has_al_settings()
}

#[cfg(test)]
fn settings_prompt_needed() -> bool {
    !unit_test_sentinel().exists()
}

/// Record that the settings prompt was answered or dismissed.
#[cfg(not(test))]
fn record_settings_prompt_shown() {
    mark_settings_prompt_shown();
}

#[cfg(test)]
fn record_settings_prompt_shown() {
    let path = unit_test_sentinel();
    if let Err(e) = ensure_parent_dir(&path).and_then(|()| std::fs::write(&path, b"")) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "failed to write unit test settings sentinel"
        );
    }
}

/// Path to the sentinel file that records the popup was shown.
fn sentinel_path() -> Option<PathBuf> {
    let data_dir = al_project::project::user_data_dir()?;
    Some(data_dir.join("al-lsp").join(".settings-prompt-shown"))
}

/// The sentinel the unit tests use in place of the one under the user data
/// directory.
#[cfg(test)]
fn unit_test_sentinel() -> PathBuf {
    crate::server::daemon::unit_test_data_dir()
        .join("al-lsp")
        .join(".settings-prompt-shown")
}

/// Check whether Zed's settings.json already has correct AL settings.
///
/// Returns true only if both `lsp.al-lsp` exists AND
/// `languages.AL.language_servers` contains "al-lsp". This prevents the
/// prompt from being skipped when settings are present but broken (e.g.
/// empty `language_servers: []`).
// In a test build the only callers are tests that run on Linux, because the
// test build of `settings_prompt_needed` reads its own sentinel.
#[cfg_attr(all(test, not(target_os = "linux")), allow(dead_code))]
fn zed_has_al_settings() -> bool {
    let Some(path) = zed_settings_path() else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return false;
    };
    if !content.contains("al-lsp") {
        return false;
    }
    let Ok(v) = strip_jsonc_comments_and_parse(&content) else {
        return false;
    };
    let has_lsp_section = v.get("lsp").and_then(|lsp| lsp.get("al-lsp")).is_some();
    let has_lang_server = v
        .get("languages")
        .and_then(|l| l.get("AL"))
        .and_then(|al| al.get("language_servers"))
        .and_then(|ls| ls.as_array())
        .map(|arr| arr.iter().any(|v| v.as_str() == Some("al-lsp")))
        .unwrap_or(false);
    has_lsp_section && has_lang_server
}

/// What one apply changed. `added` and `kept` hold dotted key paths.
#[derive(Debug)]
pub(crate) struct AppliedSettings {
    /// The old file, copied byte for byte. `None` when there was no old file.
    pub(crate) backup: Option<PathBuf>,
    /// True when `backup` already existed from an earlier apply. This apply kept it.
    pub(crate) backup_kept: bool,
    /// A copy of the file as it was before this apply, written when an
    /// earlier backup was kept and the file has changed since that backup.
    pub(crate) dated_backup: Option<PathBuf>,
    /// Keys the recommendation set because the user had no value for them.
    pub(crate) added: Vec<String>,
    /// Keys where the user's value differs from the recommendation. The user's value stays.
    pub(crate) kept: Vec<String>,
}

/// Apply recommended AL settings to Zed's settings.json.
///
/// Keeps every value the user has set and adds the keys that are missing.
/// Writes through a symbolic link to its target. Creates the file (and parent
/// directories) if needed. An old file that does not parse is left as it is.
pub(crate) fn apply_recommended_settings(
) -> Result<AppliedSettings, Box<dyn std::error::Error + Send + Sync>> {
    let settings_path = zed_settings_path().ok_or("Cannot determine Zed settings path")?;
    apply_recommended_settings_at(&settings_path)
}

pub(crate) fn apply_recommended_settings_at(
    path: &Path,
) -> Result<AppliedSettings, Box<dyn std::error::Error + Send + Sync>> {
    let settings_path = resolve_settings_target(path)?;
    let (current, content, backup, backup_kept, mode) = if settings_path.exists() {
        let content = std::fs::read_to_string(&settings_path)?;
        let stripped = al_types::jsonc::strip_json_comments(&content);
        let current: serde_json::Value = serde_json::from_str(&stripped).map_err(|e| {
            format!(
                "{} is not valid JSON, so it was left unchanged: {e}",
                settings_path.display()
            )
        })?;
        if !current.is_object() {
            return Err(format!(
                "{} does not hold a JSON object, so it was left unchanged",
                settings_path.display()
            )
            .into());
        }
        let mode = std::fs::metadata(&settings_path)?.permissions();
        let mut name = settings_path.as_os_str().to_owned();
        name.push(".bak");
        let backup_path = PathBuf::from(name);
        // An earlier apply wrote this backup from the user's original file. A
        // later apply sees the rewritten file without comments, so it must not
        // replace the backup.
        let backup_kept = std::fs::symlink_metadata(&backup_path).is_ok();
        if !backup_kept {
            std::fs::write(&backup_path, content.as_bytes())?;
            copy_file_mode(&mode, &backup_path)?;
        }
        (
            current,
            Some(content),
            Some(backup_path),
            backup_kept,
            Some(mode),
        )
    } else {
        (serde_json::json!({}), None, None, false, None)
    };

    let mut added = Vec::new();
    let mut kept = Vec::new();
    let mut merged = fill_missing(&current, &recommended_al_settings(), &mut added, &mut kept);
    put_al_lsp_first(&mut merged, &mut added, &mut kept);

    ensure_parent_dir(&settings_path)?;
    let output = serde_json::to_string_pretty(&merged)?;
    // The rewrite drops comments. When the file changed after the kept
    // backup, a dated copy keeps what the user added since.
    let dated_backup = match (&content, &backup, &mode) {
        (Some(content), Some(backup), Some(mode))
            if backup_kept
                && *content != output
                && std::fs::read(backup).ok().as_deref() != Some(content.as_bytes()) =>
        {
            Some(write_dated_backup(&settings_path, content, mode)?)
        }
        _ => None,
    };
    replace_file(&settings_path, &output, mode.as_ref())?;

    Ok(AppliedSettings {
        backup,
        backup_kept,
        dated_backup,
        added,
        kept,
    })
}

/// How many dated backups of the settings file are kept.
const DATED_BACKUPS_KEPT: usize = 5;

/// Write `content` to `<settings>.<yyyymmdd-hhmmss>.bak` (UTC) and remove the
/// oldest dated backups beyond [`DATED_BACKUPS_KEPT`].
fn write_dated_backup(
    settings_path: &Path,
    content: &str,
    mode: &std::fs::Permissions,
) -> std::io::Result<PathBuf> {
    let file_name = settings_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string());
    let parent = settings_path.parent().unwrap_or_else(|| Path::new("."));
    let stamp = utc_stamp(std::time::SystemTime::now());
    let mut path = parent.join(format!("{file_name}.{stamp}.bak"));
    let mut n = 1;
    while std::fs::symlink_metadata(&path).is_ok() {
        path = parent.join(format!("{file_name}.{stamp}-{n}.bak"));
        n += 1;
    }
    std::fs::write(&path, content.as_bytes())?;
    copy_file_mode(mode, &path)?;
    prune_dated_backups(parent, &file_name);
    Ok(path)
}

/// `yyyymmdd-hhmmss` in UTC.
fn utc_stamp(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let (year, month, day) =
        al_runtime::interpreter::value::civil_from_days((secs / 86_400) as i64);
    let rest = secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Whether `name` is a dated backup of `file_name`.
fn is_dated_backup(name: &str, file_name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix(file_name)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".bak"))
    else {
        return false;
    };
    let bytes = stamp.as_bytes();
    bytes.len() >= 15
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
}

fn prune_dated_backups(parent: &Path, file_name: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let mut dated: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| is_dated_backup(&entry.file_name().to_string_lossy(), file_name))
        .map(|entry| entry.path())
        .collect();
    dated.sort();
    let excess = dated.len().saturating_sub(DATED_BACKUPS_KEPT);
    for old in &dated[..excess] {
        if let Err(error) = std::fs::remove_file(old) {
            tracing::debug!(%error, path = %old.display(), "cannot remove an old settings backup");
        }
    }
}

/// The file that is read and written for `path`. A symbolic link resolves to
/// its target, so the link stays a link. A dangling link is an error.
fn resolve_settings_target(
    path: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(path).map_err(|e| {
            format!(
                "{} is a symbolic link whose target cannot be read, so it was left unchanged: {e}",
                path.display()
            )
            .into()
        }),
        Ok(_) => Ok(path.to_path_buf()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(e) => Err(e.into()),
    }
}

/// Writes `output` to a temp file beside `target`, gives the temp file the old
/// file's mode, and renames it over `target`.
fn replace_file(
    target: &Path,
    output: &str,
    mode: Option<&std::fs::Permissions>,
) -> std::io::Result<()> {
    let mut temp_name = target.as_os_str().to_owned();
    temp_name.push(format!(".al-lsp-{}.tmp", std::process::id()));
    let temp_path = PathBuf::from(temp_name);
    let result = std::fs::write(&temp_path, output)
        .and_then(|()| mode.map_or(Ok(()), |m| copy_file_mode(m, &temp_path)))
        .and_then(|()| std::fs::rename(&temp_path, target));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Copies the Unix mode bits of the old file. Windows has no mode bits to copy.
#[cfg(unix)]
fn copy_file_mode(from: &std::fs::Permissions, to: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(to, from.clone())
}

#[cfg(not(unix))]
fn copy_file_mode(_from: &std::fs::Permissions, _to: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The message shown after the settings were written.
pub(crate) fn applied_settings_message(applied: &AppliedSettings) -> String {
    let mut parts = vec!["Applied recommended AL settings. Reload Zed to activate.".to_string()];
    if !applied.added.is_empty() {
        parts.push(format!("Added: {}.", applied.added.join(", ")));
    }
    if !applied.kept.is_empty() {
        parts.push(format!("Kept your value for: {}.", applied.kept.join(", ")));
    }
    if let Some(backup) = &applied.backup {
        if applied.backup_kept {
            parts.push(format!(
                "The backup from the first apply at {} was kept.",
                backup.display()
            ));
            if let Some(dated) = &applied.dated_backup {
                parts.push(format!(
                    "The settings.json from before this apply is in {}.",
                    dated.display()
                ));
            }
        } else {
            parts.push(format!("The old settings.json is in {}.", backup.display()));
        }
    }
    parts.join(" ")
}

fn zed_settings_path() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let config = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })?;
        Some(config.join("zed").join("settings.json"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").ok()?;
        Some(PathBuf::from(home).join("Library/Application Support/Zed/settings.json"))
    }
    #[cfg(windows)]
    {
        let app_data = std::env::var_os("APPDATA")?;
        Some(PathBuf::from(app_data).join("Zed").join("settings.json"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// Strip JSONC comments (`//` and `/* */`) and parse as JSON.
fn strip_jsonc_comments_and_parse(
    input: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    // Zed's settings.json is JSONC: comments and a trailing comma after the
    // last property are both legal there and both rejected by serde_json. The
    // one stripper for the workspace lives in `al_types::jsonc`.
    Ok(serde_json::from_str(
        &al_types::jsonc::strip_json_comments(input),
    )?)
}

/// Fills the keys that `base` does not set from `overrides`. Objects merge key
/// by key. Any other value in `base` stays, even when it differs from the
/// recommendation. `added` gets the dotted path of each filled key and `kept`
/// the path of each user value that differs.
fn fill_missing(
    base: &serde_json::Value,
    overrides: &serde_json::Value,
    added: &mut Vec<String>,
    kept: &mut Vec<String>,
) -> serde_json::Value {
    fill_missing_at("", base, overrides, added, kept)
}

fn fill_missing_at(
    path: &str,
    base: &serde_json::Value,
    overrides: &serde_json::Value,
    added: &mut Vec<String>,
    kept: &mut Vec<String>,
) -> serde_json::Value {
    match (base, overrides) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(override_map)) => {
            let mut merged = base_map.clone();
            for (key, override_val) in override_map {
                let child = join_key_path(path, key);
                let value = match base_map.get(key) {
                    Some(base_val) => fill_missing_at(&child, base_val, override_val, added, kept),
                    None => {
                        push_leaf_paths(&child, override_val, added);
                        override_val.clone()
                    }
                };
                merged.insert(key.clone(), value);
            }
            serde_json::Value::Object(merged)
        }
        _ => {
            if base != overrides {
                kept.push(path.to_string());
            }
            base.clone()
        }
    }
}

fn join_key_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Pushes the dotted path of each value under `value`, so an added object
/// names its keys one by one.
fn push_leaf_paths(path: &str, value: &serde_json::Value, added: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                push_leaf_paths(&join_key_path(path, key), child, added);
            }
        }
        _ => added.push(path.to_string()),
    }
}

/// Puts `al-lsp` first in `languages.AL.language_servers` when the list does not
/// name it. The other servers keep their order. A value that is not a list
/// stays as it is.
fn put_al_lsp_first(
    settings: &mut serde_json::Value,
    added: &mut Vec<String>,
    kept: &mut Vec<String>,
) {
    const PATH: &str = "languages.AL.language_servers";
    let Some(servers) = settings
        .pointer_mut("/languages/AL/language_servers")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    if servers
        .iter()
        .any(|server| server.as_str() == Some("al-lsp"))
    {
        return;
    }
    servers.insert(0, serde_json::Value::String("al-lsp".to_string()));
    kept.retain(|path| path != PATH);
    added.push(PATH.to_string());
}

fn recommended_al_settings() -> serde_json::Value {
    serde_json::json!({
        "lsp": {
            "al-lsp": {
                "settings": {
                    "al.enableCodeAnalysis": true,
                    "al.backgroundCodeAnalysis": true,
                    "al.diagnosticsScope": "project",
                    "al.diagnosticsTrigger": "continuous",
                    "al.codeAnalyzers": ["CodeCop", "AppSourceCop", "UICop", "PerTenantCop"],
                    "al.enableNativeLint": true,
                    "al.enableCodeActions": true,
                    "al.inlayHints.parameterNames": true
                }
            }
        },
        "languages": {
          "AL": {
            "document_symbols": "on",
            "document_folding_ranges": "on",
            "completions": {
              "words": "fallback"
            },
            "debuggers": ["al"],
            "language_servers": ["al-lsp"],
            "semantic_tokens": "combined",
            "colorize_brackets": true,
            "inlay_hints": { "enabled": true },
          },
        }
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod settings_tests {
    use super::*;

    /// Comments in settings.json survive in a byte exact backup.
    #[test]
    fn settings_with_comments_leave_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = "// note\n{\"a\":1}";
        std::fs::write(&path, original).unwrap();

        let applied = apply_recommended_settings_at(&path).unwrap();

        let backup = applied.backup.clone().expect("an old file gets a backup");
        assert_eq!(backup, dir.path().join("settings.json.bak"));
        assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["a"], 1);
        assert_eq!(written["languages"]["AL"]["language_servers"][0], "al-lsp");
        assert!(applied_settings_message(&applied).contains("settings.json.bak"));
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "the temporary file is renamed away");
    }

    #[test]
    fn settings_without_comments_get_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{\"a\":1}").unwrap();

        let applied = apply_recommended_settings_at(&path).unwrap();

        let backup = dir.path().join("settings.json.bak");
        assert_eq!(applied.backup, Some(backup.clone()));
        assert_eq!(std::fs::read(&backup).unwrap(), "{\"a\":1}".as_bytes());
    }

    #[test]
    fn a_second_apply_keeps_the_first_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "// comment\n{\"a\":1}").unwrap();

        apply_recommended_settings_at(&path).unwrap();
        let second = apply_recommended_settings_at(&path).unwrap();

        let backup = dir.path().join("settings.json.bak");
        let text = std::fs::read_to_string(&backup).unwrap();
        assert!(text.contains("// comment"), "backup is now: {text}");
        assert!(second.backup_kept);
        assert!(applied_settings_message(&second).contains("from the first apply"));
    }

    #[test]
    fn a_change_after_the_first_apply_gets_a_dated_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "// first\n{\"a\":1}").unwrap();
        apply_recommended_settings_at(&path).unwrap();
        let november = "// added in November\n{\"a\":1,\"b\":2}";
        std::fs::write(&path, november).unwrap();

        let second = apply_recommended_settings_at(&path).unwrap();

        let dated = second.dated_backup.clone().expect("a dated backup");
        assert_eq!(std::fs::read_to_string(&dated).unwrap(), november);
        let name = dated.file_name().unwrap().to_string_lossy().into_owned();
        assert!(is_dated_backup(&name, "settings.json"), "named {name}");
        assert!(applied_settings_message(&second).contains(&dated.display().to_string()));
        let first = std::fs::read_to_string(dir.path().join("settings.json.bak")).unwrap();
        assert!(first.contains("// first"));

        // A third apply with nothing changed since writes no new copy.
        let third = apply_recommended_settings_at(&path).unwrap();
        assert!(third.dated_backup.is_none());
    }

    #[test]
    fn at_most_five_dated_backups_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for day in 1..=6 {
            let old = dir
                .path()
                .join(format!("settings.json.2026010{day}-000000.bak"));
            std::fs::write(old, "{}").unwrap();
        }
        let mode = std::fs::metadata(dir.path()).unwrap().permissions();
        std::fs::write(&path, "{}").unwrap();
        let mode = std::fs::metadata(&path)
            .map(|m| m.permissions())
            .unwrap_or(mode);
        let written = write_dated_backup(&path, "{\"new\":1}", &mode).unwrap();

        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| is_dated_backup(name, "settings.json"))
            .collect();
        left.sort();
        assert_eq!(left.len(), 5, "left: {left:?}");
        assert!(!left.iter().any(|name| name.contains("20260101")));
        assert!(!left.iter().any(|name| name.contains("20260102")));
        assert!(written.exists());
    }

    #[test]
    fn the_utc_stamp_names_the_date_and_time() {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_764_421_445);
        assert_eq!(utc_stamp(time), "20251129-130405");
    }

    /// Keeps user values, adds missing keys, and puts al-lsp first in the language servers.
    #[test]
    fn recommended_settings_keep_user_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = r#"{"lsp":{"al-lsp":{"settings":{"al.codeAnalyzers":["CodeCop","PerTenantCop"]}}},"languages":{"AL":{"language_servers":["other"]}}}"#;
        std::fs::write(&path, original).unwrap();

        let applied = apply_recommended_settings_at(&path).unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let settings = &written["lsp"]["al-lsp"]["settings"];
        assert_eq!(
            settings["al.codeAnalyzers"],
            serde_json::json!(["CodeCop", "PerTenantCop"])
        );
        assert_eq!(settings["al.diagnosticsScope"], "project");
        assert_eq!(
            written["languages"]["AL"]["language_servers"],
            serde_json::json!(["al-lsp", "other"])
        );
        assert!(applied
            .added
            .contains(&"lsp.al-lsp.settings.al.diagnosticsScope".to_string()));
        assert!(applied
            .added
            .contains(&"languages.AL.language_servers".to_string()));
        assert!(applied
            .kept
            .contains(&"lsp.al-lsp.settings.al.codeAnalyzers".to_string()));
        assert!(!applied
            .kept
            .contains(&"languages.AL.language_servers".to_string()));
        let backup = applied.backup.expect("an old file gets a backup");
        assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());
    }

    /// The link stays a link, and the file it points to gets the settings.
    #[cfg(unix)]
    #[test]
    fn recommended_settings_write_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real").join("settings.json");
        let link = dir.path().join("zed").join("settings.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        apply_recommended_settings_at(&link).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert!(written["lsp"]["al-lsp"].is_object());
        assert!(target.with_file_name("settings.json.bak").exists());
    }

    /// A 0600 file stays 0600, and so does its backup.
    #[cfg(unix)]
    #[test]
    fn recommended_settings_keep_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{\"a\":1}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        apply_recommended_settings_at(&path).unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir.path().join("settings.json.bak")), 0o600);
    }
}
