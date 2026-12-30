//! Publish file-local diagnostics first on a cold start. Cross-file checks
//! and Microsoft CodeAnalysis can then add their findings independently.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::oneshot;
use tower_lsp::lsp_types::*;

use super::lsp::LspSessionState;
use super::AlServer;

/// The latest Microsoft (compiler and analyzer) diagnostics of one file. They
/// are kept until a newer pass for the file replaces them, so every publish
/// for the file can include them.
pub(crate) struct CachedSemanticDiagnostics {
    pub(crate) diagnostics: Vec<Diagnostic>,
    // A live project compile covers the exact buffers it received. A weak
    // reference distinguishes a reopen at the same version without retaining
    // any text or confusing a restored disk result with a fresh compile.
    pub(crate) compiled_buffer: Option<std::sync::Weak<String>>,
    /// A project pass without dependency sources cannot refute these
    /// previously verified findings. Only the identical generation may use
    /// them, and only until the first pass with transaction checks.
    pub(crate) deferred: Option<DeferredTransactions>,
}

pub(crate) struct DeferredTransactions {
    revision: u64,
    findings: Vec<NativeDiagnostic>,
}

impl DeferredTransactions {
    fn restored(revision: u64, native: &[NativeDiagnostic]) -> Option<Self> {
        use al_analysis::queries::transaction_lint::{
            COMMIT_AFTER_DATABASE_CHANGE, DATABASE_WRITE_IN_TRY_STACK,
        };
        let findings: Vec<_> = native
            .iter()
            .filter(|finding| {
                matches!(
                    finding.code.as_str(),
                    COMMIT_AFTER_DATABASE_CHANGE | DATABASE_WRITE_IN_TRY_STACK
                )
            })
            .cloned()
            .collect();
        (!findings.is_empty()).then_some(Self { revision, findings })
    }
}

impl CachedSemanticDiagnostics {
    fn pending(&mut self, revision: u64, waiting: bool) -> &[NativeDiagnostic] {
        if !waiting
            || self
                .deferred
                .as_ref()
                .is_some_and(|d| d.revision != revision)
        {
            self.deferred = None;
        }
        self.deferred
            .as_ref()
            .map_or(&[], |d| d.findings.as_slice())
    }
}

mod edits;
mod transactions;
pub(crate) use transactions::CachedTransactions;
use transactions::{is_transaction, transaction_anchors, TransactionLookup};

pub(crate) struct DiagnosticPublicationState {
    pub(crate) semantic_cache: std::sync::Arc<
        tokio::sync::Mutex<std::collections::HashMap<Url, CachedSemanticDiagnostics>>,
    >,
    pub(crate) published_uris: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<Url>>>,
    pub(crate) session: LspSessionState,
    pub(crate) initial_pass: std::sync::Weak<StartupPass>,
    /// The first initialization can preview saved reports. The receiver
    /// completes when the indexed pass finishes checking those reports.
    pub(crate) startup: Option<(Arc<StartupPass>, oneshot::Receiver<()>)>,
    /// Reindex has no startup compiler task. Borrow the running server only
    /// when a generation is published, including after a download prompt.
    pub(super) reindex: std::sync::Weak<AlServer>,
}

struct Preview {
    payload: u64,
    tab: Option<Box<OpeningTab>>,
}

/// Only an identical versioned native report can be extended by a preview.
/// Retain the original list so a failed scan can put it back.
struct OpeningTab {
    text: std::sync::Weak<String>,
    version: i32,
    revision: u64,
    native: Vec<Diagnostic>,
    acknowledged: bool,
}

impl OpeningTab {
    fn same_buffer(&self, text: &Arc<String>, version: i32) -> bool {
        self.version == version && self.text.ptr_eq(&Arc::downgrade(text))
    }
}

pub(crate) struct StartupPass {
    server: std::sync::Weak<AlServer>,
    previewed: std::sync::Mutex<std::collections::HashMap<Url, Preview>>,
    /// Set to `Some(true)` once the startup compiler pass may run, which is
    /// when the semantic cache is reset, so the pass runs next to the native
    /// project publish. `Some(false)` means it does not run.
    pub(crate) ready: Arc<tokio::sync::watch::Sender<Option<bool>>>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkspaceDiagnosticError {
    #[error("workspace diagnostic path cannot be represented as a file URI: {}", .0.display())]
    InvalidFilePath(PathBuf),
    #[error("workspace diagnostic analysis failed: {0}")]
    Analysis(String),
    #[error("workspace diagnostic worker failed: {0}")]
    Worker(String),
}

pub(crate) fn full_diagnostic_report(items: Vec<Diagnostic>) -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id: None,
                items,
            },
        },
    ))
}

/// Return true if the URI points to a file inside the al-lsp symbol cache.
///
/// Cache files are virtual AL outlines extracted from .app packages — Zed can
/// navigate to them for go-to-definition, but they are not workspace files so
/// diagnostics must not be published for them.
pub(crate) fn is_cache_path(uri: &Url) -> bool {
    if let Ok(path) = uri.to_file_path() {
        let cache_root = al_symbols::virtual_file::cache_dir();
        path.starts_with(&cache_root)
    } else {
        false
    }
}

/// Compute diagnostics for a document (syntax + lint + optional bridge).
///
/// Runs both Phase 1 (syntax errors + lint) and Phase 2 (bridge/semantic analysis)
/// and returns the combined `Vec<Diagnostic>`.
///
/// Used by the pull path (`textDocument/diagnostic`). The push path
/// (`publish_diagnostics`) keeps its own two-phase publish logic for instant
/// Phase-1 feedback.
pub(crate) async fn compute_diagnostics(
    server: &AlServer,
    uri: &Url,
    text: &str,
) -> Vec<Diagnostic> {
    let mut diagnostics: Vec<Diagnostic> = syntax_diagnostics(server, uri)
        .await
        .iter()
        .map(syntax_diag_to_lsp)
        .collect();

    if let Some(output) = run_semantic_analysis(server, uri, text).await {
        if output.is_current(&server.workspace, &server.session).await {
            merge_semantic(&mut diagnostics, &output.diagnostics);
        }
    }

    diagnostics
}

/// A native syntax or binding error can arrive immediately, before CodeAnalysis
/// reports the same error. LSP replaces the entire list on each publish and
/// considers different sources distinct. Keep the compiler's copy only when
/// code, message, severity and span all agree.
fn merge_semantic(diagnostics: &mut Vec<Diagnostic>, semantic: &[Diagnostic]) {
    if !diagnostics.is_empty() && !semantic.is_empty() {
        // lsp-types Range has no Hash implementation.
        let span = |range: Range| {
            [
                range.start.line,
                range.start.character,
                range.end.line,
                range.end.character,
            ]
        };
        let reported: std::collections::HashMap<_, _> = semantic
            .iter()
            .filter(|d| d.source.as_deref() == Some("al-analyzer"))
            .filter_map(|d| {
                Some((
                    (span(d.range), d.code.as_ref()?, d.message.as_str()),
                    d.severity,
                ))
            })
            .collect();
        diagnostics.retain(|d| {
            !matches!(d.source.as_deref(), Some("al-native" | "al"))
                || d.code.as_ref().is_none_or(|code| {
                    reported.get(&(span(d.range), code, d.message.as_str())) != Some(&d.severity)
                })
        });
    }
    diagnostics.extend_from_slice(semantic);
}

/// Native rules and the analyzer whose rule reports the same thing: AL-NL007
/// (control without a tooltip) and CodeCop's AA0218, AL-NL005 (a read
/// without SetLoadFields) and ALCops PlatformCop's PC0030.
const NATIVE_RULES_COVERED_BY_ANALYZERS: &[(&str, &str)] =
    &[("AL-NL007", "codecop"), ("AL-NL005", "alcops.platformcop")];

/// The native rules a configured analyzer already covers. An entry is
/// matched by its bare name, whatever the spelling: `CodeCop`, `${CodeCop}`,
/// `${analyzerFolder}ALCops.PlatformCop.dll`, or a path to the DLL.
fn native_rules_covered_by(configured_analyzers: &[String]) -> Vec<&'static str> {
    let names: Vec<String> = configured_analyzers
        .iter()
        .map(|entry| {
            let entry = entry.trim();
            let entry = entry.strip_prefix("${analyzerFolder}").unwrap_or(entry);
            let file = entry.rsplit(['/', '\\']).next().unwrap_or(entry);
            al_project::analyzers::analyzer_name(file).to_ascii_lowercase()
        })
        .collect();
    NATIVE_RULES_COVERED_BY_ANALYZERS
        .iter()
        .filter(|(_, analyzer)| names.iter().any(|name| name == analyzer))
        .map(|(rule, _)| *rule)
        .collect()
}

/// The configuration native lint runs with. A native rule that a configured
/// analyzer covers is off while the compiler pass can run (code analysis on,
/// a toolchain found), so a finding is not listed twice. A rule turned on
/// explicitly in `al.nativeLintRules` stays on.
pub(crate) async fn native_lint_config(
    workspace: &al_workspace::Workspace,
    config: al_project::config::AlConfig,
) -> al_project::config::AlConfig {
    native_lint_config_at(workspace, config, None).await
}

async fn native_lint_config_at(
    workspace: &al_workspace::Workspace,
    mut config: al_project::config::AlConfig,
    staged_root: Option<&Path>,
) -> al_project::config::AlConfig {
    let compiler_pass_runs = config.enable_code_analysis
        && config.background_code_analysis
        && workspace.toolchain.read().await.is_some();
    if compiler_pass_runs {
        let project_root = match staged_root {
            Some(root) => Some(root.to_path_buf()),
            None => workspace
                .project
                .read()
                .await
                .as_ref()
                .map(|p| p.root.clone()),
        };
        let analyzers = match project_root {
            Some(root) => config.effective_code_analyzers(&root),
            None => config.code_analyzers.clone(),
        };
        for rule in native_rules_covered_by(&analyzers) {
            config
                .native_lint_rules
                .entry(rule.to_string())
                .or_insert(false);
        }
    }
    config
}

/// Remove native findings of rules `config` turns off.
fn drop_silenced_native_rules(
    diagnostics: &mut Vec<Diagnostic>,
    config: &al_project::config::AlConfig,
) {
    diagnostics.retain(|diagnostic| match &diagnostic.code {
        Some(NumberOrString::String(code)) => config.native_lint_rules.get(code) != Some(&false),
        _ => true,
    });
}

/// Phase 1 syntax and lint diagnostics for `uri`.
///
/// The project root is read and released before the config guard is taken, so
/// no guard is held across an await. `did_change_configuration` holds the
/// project write guard while it waits for the config write guard. A config
/// read guard held across `project.read()` here waited on that writer while
/// the writer waited on it, and the generation write guard the writer also
/// holds then stalled every other request.
async fn syntax_diagnostics(
    server: &AlServer,
    uri: &Url,
) -> Vec<al_analysis::queries::diagnostics::SyntaxDiagnostic> {
    native_diagnostics(server, uri, NativePass::Full).await
}

/// Which native rules a per-document run covers.
#[derive(Clone, Copy)]
enum NativePass {
    /// Syntax, lint and the cheap project rules, without the call graph.
    Fast,
    /// Only `AL-NL003/4`, which need the resolved call graph.
    Transaction,
    /// Everything, as `workspace/diagnostic` and pull diagnostics report.
    Full,
}

async fn native_diagnostics(
    server: &AlServer,
    uri: &Url,
    pass: NativePass,
) -> Vec<al_analysis::queries::diagnostics::SyntaxDiagnostic> {
    native_diagnostics_of(&server.workspace, uri, pass).await
}

async fn native_diagnostics_of(
    workspace: &Arc<al_workspace::Workspace>,
    uri: &Url,
    pass: NativePass,
) -> Vec<al_analysis::queries::diagnostics::SyntaxDiagnostic> {
    let revision = workspace.generation_revision();
    let diagnostics = native_diagnostics_once(workspace, uri, pass).await;
    // A concurrent index swap or edit can make the native rules reject
    // their snapshot. That is a retry, not an error in the user's app.json.
    // Keep the normal edit path lock-free. On a failed snapshot only, let
    // any writer finish and repeat the read against a stable generation.
    if !matches!(pass, NativePass::Transaction)
        && diagnostics
            .iter()
            .any(|d| matches!(d.code.as_str(), "AL-NC000" | "AL-NL000"))
    {
        let _generation = workspace.generation_lock.read().await;
        if workspace.generation_revision() != revision {
            return native_diagnostics_once(workspace, uri, pass).await;
        }
    }
    diagnostics
}

async fn native_diagnostics_once(
    workspace: &Arc<al_workspace::Workspace>,
    uri: &Url,
    pass: NativePass,
) -> Vec<al_analysis::queries::diagnostics::SyntaxDiagnostic> {
    let project_root = workspace
        .project
        .read()
        .await
        .as_ref()
        .map(|project| project.root.clone());
    let config = workspace.config.read().await.clone();
    let config = native_lint_config(workspace, config).await;
    // Native lint walks the project for its cross-file rules, which takes
    // hundreds of milliseconds on a real project. On the blocking pool it
    // does not hold up the requests (semantic tokens, inlay hints) that the
    // editor sends right after an open.
    let workspace = Arc::clone(workspace);
    let uri = uri.clone();
    match crate::server::cancel::spawn_blocking(move || {
        use al_analysis::queries::diagnostics as native;
        let root = project_root.as_deref();
        match pass {
            NativePass::Fast => {
                native::syntax_diagnostics_fast_at_root(&workspace, &uri, &config, root)
            }
            NativePass::Transaction => {
                #[cfg(test)]
                if let Some(pause) =
                    crate::server::cancel::test_pause::pause_for_workspace(&workspace)
                {
                    pause.wait();
                }
                native::transaction_diagnostics_for_uri(&workspace, &uri, &config, root)
            }
            NativePass::Full => native::syntax_diagnostics_at_root(&workspace, &uri, &config, root),
        }
    })
    .await
    {
        Ok(diagnostics) => diagnostics,
        Err(error) => {
            tracing::error!(%error, "native diagnostics worker failed");
            Vec::new()
        }
    }
}

/// Compute project-scope diagnostics keyed by file for `workspace/diagnostic`.
///
/// Aggregates the diagnostics the project already produces per file:
///
/// * **Open documents** get the full per-document treatment (syntax + bridge)
///   via [`compute_diagnostics`], so they match the single-document pull handler
///   exactly. The DocumentStore text is authoritative — it carries unsaved edits.
/// * **Every other indexed workspace file** gets native diagnostics from its
///   cached parse plus the latest project compiler findings. This avoids a
///   separate compiler request per unopened file.
///
/// Files with no diagnostics are dropped, so a clean workspace yields an empty
/// `Vec`. Returns `(uri, document_version, diagnostics)`; `version` is `Some`
/// only for open documents.
pub(crate) async fn compute_workspace_diagnostics(
    server: &AlServer,
) -> Result<Vec<(Url, Option<i64>, Vec<Diagnostic>)>, WorkspaceDiagnosticError> {
    let mut reports: Vec<(Url, Option<i64>, Vec<Diagnostic>)> = Vec::new();
    let mut covered: std::collections::HashSet<Url> = std::collections::HashSet::new();

    // Phase 1 — open documents (syntax + bridge), reusing the canonical path.
    for uri in server.workspace.documents.open_uris() {
        if is_cache_path(&uri) {
            continue;
        }
        let Some(text) = server.workspace.documents.get_text_arc(&uri) else {
            continue;
        };
        let diags = compute_diagnostics(server, &uri, &text).await;
        let version = server
            .workspace
            .documents
            .get_client_version(&uri)
            .map(|v| v as i64);
        covered.insert(uri.clone());
        if !diags.is_empty() {
            reports.push((uri, version, diags));
        }
    }

    // Unopened files have compiler results too when project analysis runs.
    // Pull and push clients must see the same list after that pass.
    let config = server.workspace.config.read().await.clone();
    let config = native_lint_config(&server.workspace, config).await;
    let project_root = server
        .workspace
        .project
        .read()
        .await
        .as_ref()
        .map(|project| project.root.clone());
    let native = al_analysis::queries::diagnostics::workspace_syntax_diagnostics_at_root(
        &server.workspace,
        &config,
        project_root.as_deref(),
    )
    .map_err(|error| WorkspaceDiagnosticError::Analysis(error.to_string()))?;
    let semantic = server.semantic_diagnostic_cache.lock().await;
    for (path, diags) in native {
        let uri = Url::from_file_path(&path)
            .map_err(|()| WorkspaceDiagnosticError::InvalidFilePath(path.clone()))?;
        if covered.contains(&uri) || is_cache_path(&uri) {
            continue;
        }
        let mut lsp: Vec<Diagnostic> = diags.iter().map(syntax_diag_to_lsp).collect();
        if config.diagnostics_scope == al_project::config::DiagnosticsScope::Project {
            if let Some(cached) = semantic.get(&uri) {
                merge_semantic(&mut lsp, &cached.diagnostics);
            }
        }
        if !lsp.is_empty() {
            reports.push((uri, None, lsp));
        }
    }

    Ok(reports)
}

/// What the project pass read for one URI while staging its report or its
/// clear: the file index entry and, when the document is open, its text and
/// client version.
///
/// Every write to either one stores a new `Arc`, and this input holds the
/// staged `Arc`s, so pointer equality tells whether either was replaced.
struct StagedInput {
    /// The file index key of `uri`, `None` when `uri` is not a file URI.
    path: Option<std::path::PathBuf>,
    source: Option<Arc<(String, tree_sitter::Tree)>>,
    document: Option<(Arc<String>, i32)>,
}

impl StagedInput {
    fn read(
        workspace: &al_workspace::Workspace,
        path: Option<std::path::PathBuf>,
        uri: &Url,
    ) -> Self {
        Self {
            source: path
                .as_deref()
                .and_then(|path| workspace.file_index.cached_parse_entry(path)),
            document: workspace.documents.get_text_and_client_version(uri),
            path,
        }
    }

    fn client_version(&self) -> Option<i32> {
        self.document.as_ref().map(|(_, version)| *version)
    }

    /// Whether the file index entry and the document text and version for
    /// `uri` are still the ones this input was read from.
    fn is_current(&self, workspace: &al_workspace::Workspace, uri: &Url) -> bool {
        let source = self
            .path
            .as_deref()
            .and_then(|path| workspace.file_index.cached_parse_entry(path));
        let same_source = match (&self.source, &source) {
            (Some(staged), Some(current)) => Arc::ptr_eq(staged, current),
            (None, None) => true,
            _ => false,
        };
        let document = workspace.documents.get_text_and_client_version(uri);
        same_source && project_result_is_current(self.document.as_ref(), document.as_ref())
    }
}

/// One staging attempt of the project pass.
struct StagedPass {
    /// All indexed files, including native-clean files whose compiler findings
    /// can arrive between staging and publishing. Also includes any previous
    /// publication outside the index that may need a clear.
    reports: std::collections::BTreeMap<Url, (StagedInput, Vec<Diagnostic>)>,
    /// The pass left out the transaction rules because the dependency
    /// source index was not built.
    without_transactions: bool,
}

/// What the project pass reads under the generation read guard: the parse
/// entries it computes from, and the input of each URI it may report or
/// clear, all from one generation.
struct ProjectSnapshot {
    files: Vec<al_workspace::IndexedFile>,
    inputs: std::collections::HashMap<Url, StagedInput>,
}

/// Take the [`ProjectSnapshot`]. The caller holds the generation read guard.
async fn take_project_snapshot(
    workspace: &al_workspace::Workspace,
    published_uris: &tokio::sync::Mutex<std::collections::HashSet<Url>>,
    force_clear_uri: Option<&Url>,
) -> Result<ProjectSnapshot, WorkspaceDiagnosticError> {
    let files = al_analysis::queries::diagnostics::project_snapshot(workspace)
        .map_err(|error| WorkspaceDiagnosticError::Analysis(error.to_string()))?;
    let mut inputs = std::collections::HashMap::new();
    for file in &files {
        let Ok(uri) = Url::from_file_path(&file.path) else {
            return Err(WorkspaceDiagnosticError::InvalidFilePath(file.path.clone()));
        };
        let document = workspace.documents.get_text_and_client_version(&uri);
        inputs.insert(
            uri,
            StagedInput {
                path: Some(file.path.clone()),
                source: Some(Arc::clone(&file.entry)),
                document,
            },
        );
    }
    let published: Vec<Url> = published_uris.lock().await.iter().cloned().collect();
    for uri in published.into_iter().chain(force_clear_uri.cloned()) {
        if let std::collections::hash_map::Entry::Vacant(entry) = inputs.entry(uri) {
            let input = StagedInput::read(workspace, entry.key().to_file_path().ok(), entry.key());
            entry.insert(input);
        }
    }
    Ok(ProjectSnapshot { files, inputs })
}

/// Compute the bridge-free project diagnostic generation used by push
/// diagnostics from `snapshot`. The caller merges compiler findings as it sends.
type NativeDiagnostic = al_analysis::queries::diagnostics::SyntaxDiagnostic;
type NativeReports = std::collections::BTreeMap<PathBuf, Vec<NativeDiagnostic>>;

/// Both startup paths walk the same parse entries. The full project pass
/// reuses these rows for files whose contents the editor did not replace.
async fn local_reports(
    workspace: &Arc<al_workspace::Workspace>,
    files: Vec<al_workspace::IndexedFile>,
    config: &al_project::config::AlConfig,
    staged_root: Option<&Path>,
) -> Option<NativeReports> {
    let config = native_lint_config_at(workspace, config.clone(), staged_root).await;
    let worker = Arc::clone(workspace);
    let rows = crate::server::cancel::spawn_blocking(move || {
        al_analysis::queries::diagnostics::file_diagnostics_of(&worker, files, &config)
    })
    .await
    .ok()?
    .ok()?;
    let local: NativeReports = rows
        .into_iter()
        .filter(|(_, findings)| !findings.is_empty())
        .collect();
    (!local.is_empty()).then_some(local)
}

async fn compute_workspace_push_diagnostics(
    workspace: std::sync::Arc<al_workspace::Workspace>,
    snapshot: ProjectSnapshot,
    mut retain: Option<&mut NativeReports>,
) -> Result<StagedPass, WorkspaceDiagnosticError> {
    let config = workspace.config.read().await.clone();
    let config = native_lint_config(&workspace, config).await;
    let project_root = workspace
        .project
        .read()
        .await
        .as_ref()
        .map(|project| project.root.clone());
    let worker_workspace = std::sync::Arc::clone(&workspace);
    let ProjectSnapshot { files, mut inputs } = snapshot;
    // The transaction rules need the dependency source index, which can take
    // tens of seconds to build. Until it is built the lists go out without
    // them, and the caller sends them again once a background build ends.
    let without_transactions =
        al_analysis::queries::diagnostics::transaction_rules_wait_for_index(&workspace, &config);
    let transactions = if without_transactions {
        al_analysis::queries::diagnostics::TransactionRules::Skip
    } else {
        al_analysis::queries::diagnostics::TransactionRules::Include
    };
    // With the cancel flag of the debounced task, so an aborted pass stops
    // its walk between files.
    let native = crate::server::cancel::spawn_blocking(move || {
        al_analysis::queries::diagnostics::workspace_syntax_diagnostics_of(
            &worker_workspace,
            files,
            &config,
            project_root.as_deref(),
            transactions,
        )
    })
    .await
    .map_err(|error| WorkspaceDiagnosticError::Worker(error.to_string()))?
    .map_err(|error| WorkspaceDiagnosticError::Analysis(error.to_string()))?;

    let mut reports = std::collections::BTreeMap::new();
    if let Some(previous) = &mut retain {
        previous.clear();
    }
    for (path, native_for_file) in native {
        let Ok(uri) = Url::from_file_path(&path) else {
            return Err(WorkspaceDiagnosticError::InvalidFilePath(path));
        };
        if is_cache_path(&uri) {
            continue;
        }
        let diagnostics: Vec<Diagnostic> = native_for_file.iter().map(syntax_diag_to_lsp).collect();
        if let Some(previous) = &mut retain {
            if !native_for_file.is_empty() {
                previous.insert(path.clone(), native_for_file);
            }
        }
        // A finding on a path the snapshot did not hold (a configuration
        // file) is sent only while that path has no parse and no document.
        let input = inputs.remove(&uri).unwrap_or(StagedInput {
            path: Some(path),
            source: None,
            document: None,
        });
        reports.insert(uri, (input, diagnostics));
    }
    reports.extend(
        inputs
            .into_iter()
            .map(|(uri, input)| (uri, (input, Vec::new()))),
    );
    Ok(StagedPass {
        reports,
        without_transactions,
    })
}

/// Publish the workspace diagnostic generation: each file whose list differs
/// from the one the client shows, and an empty list for each file that became
/// clean.
///
/// Cross-file native rules (duplicate identities, dependency and architecture
/// checks) can change on an open, close, save, or reindex of a *different*
/// document. Publishing only non-empty results leaves stale diagnostics in the
/// client indefinitely, so this helper explicitly covers every indexed/open
/// URI and overlays the computed non-empty reports.
pub(crate) async fn publish_workspace_diagnostics(server: &AlServer) {
    publish_workspace_diagnostics_parts(
        std::sync::Arc::clone(&server.workspace),
        server.client.clone(),
        std::sync::Arc::clone(&server.semantic_diagnostic_cache),
        std::sync::Arc::clone(&server.workspace_diagnostic_uris),
        None,
        &server.session,
    )
    .await;
}

pub(crate) async fn publish_workspace_diagnostics_parts(
    workspace: std::sync::Arc<al_workspace::Workspace>,
    client: tower_lsp::Client,
    semantic_cache: std::sync::Arc<
        tokio::sync::Mutex<std::collections::HashMap<Url, CachedSemanticDiagnostics>>,
    >,
    published_uris: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<Url>>>,
    force_clear_uri: Option<Url>,
    session: &LspSessionState,
) -> bool {
    publish_workspace_and_collect(
        workspace,
        client,
        semantic_cache,
        published_uris,
        force_clear_uri,
        session,
        None,
    )
    .await
}

async fn publish_workspace_and_collect(
    workspace: std::sync::Arc<al_workspace::Workspace>,
    client: tower_lsp::Client,
    semantic_cache: std::sync::Arc<
        tokio::sync::Mutex<std::collections::HashMap<Url, CachedSemanticDiagnostics>>,
    >,
    published_uris: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<Url>>>,
    force_clear_uri: Option<Url>,
    session: &LspSessionState,
    mut retain: Option<&mut NativeReports>,
) -> bool {
    // The snapshot is taken under the generation read lock. didOpen,
    // didChange, didClose and reindex take the write lock while they change
    // the document store, the file index and the parse caches, and
    // `coherent_snapshot` read without the lock met a half applied edit and
    // failed with MissingCachedParse or GenerationChanged during ordinary
    // typing. The lock is released before the pass computes, so an edit is
    // applied while it runs: the parse entries of the snapshot do not change,
    // and the native rules, which read the live workspace, are checked by the
    // revision. A pass whose revision moved computes again. The last attempt
    // holds the lock through its compute, as every attempt did before, so a
    // pass that keeps meeting edits (a close and reopen loop, a reindex)
    // still publishes one coherent generation.
    //
    // Each send holds `diagnostic_publication`, with the URI's `is_current`
    // check right before it, so an edit is applied while the notifications
    // go out and a close's clear cannot be followed by a report this pass
    // checked before the close. A URI whose list is the one the pass last
    // sent, with nothing sent for it since, is not sent again.
    //
    // The retry is bounded. `on_document_change` bumps the revision on every
    // keystroke, so on a project where the pass takes longer than the typing
    // gaps an unbounded loop recomputed forever and published nothing: with
    // `diagnosticsScope: "project"` the user saw no diagnostics at all while
    // typing. After MAX_STAGING_ATTEMPTS the last computed result is
    // published for every URI whose input is unchanged since the snapshot. A
    // URI that changed is left to whatever changed it: the document's own
    // publish, the pass `did_close` runs, or the debounced pass that the last
    // keystroke or file change on disk armed.
    const MAX_STAGING_ATTEMPTS: u32 = 3;
    for attempt in 1..=MAX_STAGING_ATTEMPTS {
        if session.is_cancelled() {
            return false;
        }
        let generation = workspace.generation_lock.read().await;
        let revision = workspace.generation_revision();
        let snapshot =
            take_project_snapshot(&workspace, &published_uris, force_clear_uri.as_ref()).await;
        let held = if attempt == MAX_STAGING_ATTEMPTS {
            Some(generation)
        } else {
            drop(generation);
            None
        };

        let staged = match snapshot {
            Ok(snapshot) => {
                compute_workspace_push_diagnostics(
                    Arc::clone(&workspace),
                    snapshot,
                    retain.as_deref_mut(),
                )
                .await
            }
            Err(error) => Err(error),
        };
        drop(held);
        let staged = match staged {
            Ok(staged) => staged,
            Err(error) => {
                if session.is_cancelled() || crate::server::cancel::is_cancelled() {
                    return false;
                }
                // An edit during the compute can fail a native rule's own
                // read. The pass that edit armed computes again.
                if workspace.generation_revision() != revision {
                    if attempt < MAX_STAGING_ATTEMPTS {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    tracing::debug!(%error, "project diagnostics: generation moved, pass dropped");
                    return false;
                }
                tracing::error!(%error, "project diagnostics generation failed");
                client
                    .show_message(
                        MessageType::ERROR,
                        format!("AL project diagnostics failed: {error}"),
                    )
                    .await;
                return false;
            }
        };

        if session.is_cancelled() {
            return false;
        }
        // Skip clean files with nothing to clear. A concurrent writer with
        // new findings schedules its own publish. Never snapshot the findings
        // themselves here: the client can take seconds to drain a large pass.
        let mut reports = staged.reports;
        {
            let published = published_uris.lock().await.clone();
            let semantic = semantic_cache.lock().await;
            reports.retain(|uri, (_, native)| {
                !native.is_empty()
                    || force_clear_uri.as_ref() == Some(uri)
                    || published.contains(uri)
                    || semantic
                        .get(uri)
                        .is_some_and(|cached| !cached.diagnostics.is_empty())
            });
        }

        // Waiting for the semantic cache is part of staging. An edit while
        // we wait should refresh the snapshot before the first send, just
        // like an edit during the native pass.
        if workspace.generation_revision() != revision && attempt < MAX_STAGING_ATTEMPTS {
            tokio::task::yield_now().await;
            continue;
        }

        // Lock only one URI's send at a time. An edit can therefore proceed
        // between notifications, even when a client is slow to read them.
        for (uri, (input, mut diagnostics)) in reports {
            if session.is_cancelled() {
                return false;
            }
            // Only a complete project pass can replace the graph findings.
            // Prepare local evidence before taking the per-report send lock.
            let transactions = if !staged.without_transactions {
                if let Some((text, _)) = &input.document {
                    let findings: Vec<_> = diagnostics
                        .iter()
                        .filter(|d| is_transaction(d))
                        .cloned()
                        .collect();
                    let anchors = transaction_anchors(
                        &workspace,
                        &uri,
                        text,
                        TransactionLookup::positions(&findings),
                    )
                    .await;
                    Some(CachedTransactions::verified(text, findings, anchors))
                } else {
                    None
                }
            } else {
                None
            };
            let mut sent = workspace.diagnostic_publication.lock().await;
            if !project_scope(&workspace).await {
                return false;
            }
            if !input.is_current(&workspace, &uri) {
                tracing::debug!(uri = %uri, "project diagnostics: input changed after staging, skipped");
                continue;
            }
            if let Some(transactions) = transactions {
                let mut cache = session.transaction_cache.lock().await;
                if !input.is_current(&workspace, &uri) {
                    continue;
                }
                if workspace.generation_revision() == revision {
                    if transactions.diagnostics.is_empty() {
                        cache.remove(&uri);
                    } else {
                        cache.insert(uri.clone(), transactions);
                    }
                } else if !transactions.diagnostics.is_empty() || cache.contains_key(&uri) {
                    // Another file can change a call path without changing this buffer.
                    continue;
                }
            }
            // A removed file can have an old compiler entry until the next
            // project analysis. Never resurrect diagnostics for that path.
            if input.source.is_some() || !diagnostics.is_empty() {
                if let Some(cached) = semantic_cache.lock().await.get_mut(&uri) {
                    let pending = cached
                        .pending(workspace.generation_revision(), staged.without_transactions);
                    if !pending.is_empty() {
                        diagnostics.extend(pending.iter().map(syntax_diag_to_lsp));
                        if let (Some(retain), Some(path)) =
                            (retain.as_deref_mut(), input.path.as_ref())
                        {
                            retain
                                .entry(path.clone())
                                .or_default()
                                .extend_from_slice(pending);
                        }
                    }
                    merge_semantic(&mut diagnostics, &cached.diagnostics);
                }
            }
            let version = input.client_version();
            if diagnostics.is_empty() {
                if force_clear_uri.as_ref() == Some(&uri)
                    || published_uris.lock().await.contains(&uri)
                {
                    client
                        .publish_diagnostics(uri.clone(), Vec::new(), version)
                        .await;
                    sent.forget(uri.as_str());
                    published_uris.lock().await.remove(&uri);
                }
                continue;
            }
            send_report(&client, &mut sent, &uri, diagnostics, version).await;
            published_uris.lock().await.insert(uri);
        }
        if staged.without_transactions {
            send_transaction_rules_when_index_built(
                workspace,
                client,
                semantic_cache,
                published_uris,
                session.clone(),
            );
        }
        return true;
    }
    false
}

/// Build the dependency source index in the background, then run the
/// project pass again, which now includes the transaction rules and sends
/// the lists they change. One build runs at a time: a pass that finds one
/// claimed leaves the republish to it.
fn send_transaction_rules_when_index_built(
    workspace: std::sync::Arc<al_workspace::Workspace>,
    client: tower_lsp::Client,
    semantic_cache: std::sync::Arc<
        tokio::sync::Mutex<std::collections::HashMap<Url, CachedSemanticDiagnostics>>,
    >,
    published_uris: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<Url>>>,
    session: LspSessionState,
) {
    if !workspace.claim_dependency_source_build() {
        return;
    }
    tokio::spawn(async move {
        let builder = std::sync::Arc::clone(&workspace);
        let built = tokio::task::spawn_blocking(move || {
            builder.get_or_build_dependency_source_index().map(drop)
        })
        .await;
        workspace.release_dependency_source_build();
        match built {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "dependency source index build failed");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "dependency source index worker failed");
                return;
            }
        }
        if session.is_cancelled() || !project_scope(&workspace).await {
            return;
        }
        // Boxed: this future is part of the one that spawned it.
        Box::pin(publish_workspace_diagnostics_parts(
            workspace,
            client,
            semantic_cache,
            published_uris,
            None,
            &session,
        ))
        .await;
    });
}

/// Whether the configured diagnostics scope is the project.
async fn project_scope(workspace: &al_workspace::Workspace) -> bool {
    workspace.config.read().await.diagnostics_scope == al_project::config::DiagnosticsScope::Project
}

/// Called under the publication lock for one URI. Both live and restored
/// reports use the same versioned fingerprint. Return it only for a new
/// publication so a cancelled startup can withdraw its own preview.
async fn send_report(
    client: &tower_lsp::Client,
    sent: &mut al_workspace::SentDiagnostics,
    uri: &Url,
    diagnostics: Vec<Diagnostic>,
    version: Option<i32>,
) -> Option<u64> {
    let payload = payload_hash(&diagnostics, version);
    if payload.is_some_and(|hash| sent.is_sent(uri.as_str(), hash)) {
        return None;
    }
    client
        .publish_diagnostics(uri.clone(), diagnostics, version)
        .await;
    match payload {
        Some(hash) => sent.record(uri.as_str(), hash),
        None => sent.forget(uri.as_str()),
    }
    payload
}

/// A hash of the list and version a publish sends, `None` when the list does
/// not serialize, which then is always sent.
fn payload_hash(diagnostics: &[Diagnostic], version: Option<i32>) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = serde_json::to_vec(diagnostics).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    version.hash(&mut hasher);
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// The cached disk ranges belong to the indexed text, which didOpen is
/// about to replace. Use the same edit as didChange before publishing
/// the first versioned report. The caller holds the generation write lock.
pub(super) async fn remap_opening_tab(server: &AlServer, uri: &Url, path: &Path, text: &str) {
    let mut cache = server.semantic_diagnostic_cache.lock().await;
    let Some(cached) = cache.get_mut(uri) else {
        return;
    };
    let Some(old) = server.workspace.file_index.files.get(path) else {
        // Without the old text there is no reliable way to move a range.
        cache.remove(uri);
        return;
    };
    if !cached.diagnostics.is_empty() {
        cached.remap(&old, text, al_syntax::parser::changed_span(&old, text));
    }
}

pub(super) async fn compiled_buffer_is_current(
    server: &AlServer,
    uri: &Url,
    text: &Arc<String>,
) -> bool {
    server
        .semantic_diagnostic_cache
        .lock()
        .await
        .get(uri)
        .and_then(|cached| cached.compiled_buffer.as_ref())
        .is_some_and(|buffer| buffer.ptr_eq(&Arc::downgrade(text)))
}

pub(crate) async fn publish_diagnostics(
    server: &AlServer,
    uri: &Url,
    text: Arc<String>,
    expected_client_version: i32,
) {
    publish_queued_diagnostics(
        server,
        uri,
        text,
        expected_client_version,
        FileTrigger::Refresh,
    )
    .await;
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FileTrigger {
    Open,
    Refresh,
    /// Earliest time the expensive checks may start for this edit.
    Edit(tokio::time::Instant),
    /// The project compiler will check this exact buffer with its callers.
    ProjectSave,
}

pub(crate) async fn publish_queued_diagnostics(
    server: &AlServer,
    uri: &Url,
    text: Arc<String>,
    expected_client_version: i32,
    trigger: FileTrigger,
) {
    if server.session.is_cancelled() {
        return;
    }
    // skip diagnostics for virtual symbol cache files — they are not
    // workspace files and Zed logs a warning for every publishDiagnostics on them.
    if is_cache_path(uri) {
        tracing::debug!(uri = %uri, "publish_diagnostics: skipping cache file");
        return;
    }
    if !document_snapshot_is_current(server, uri, &text, expected_client_version) {
        tracing::debug!(
            uri = %uri,
            expected_client_version,
            "publish_diagnostics: document version changed before analysis; skipping stale generation"
        );
        return;
    }

    tracing::debug!(uri = %uri, text_len = text.len(), "publish_diagnostics: entry");
    let native_revision = server.workspace.generation_revision();
    let mut diagnostics = Vec::new();

    // Reuse the parse tree already cached by update_workspace_index to avoid a
    // redundant parse on every did_open or did_change.
    {
        let parse_start = std::time::Instant::now();
        let syntax_diags = native_diagnostics(server, uri, NativePass::Fast).await;
        let parse_elapsed = parse_start.elapsed();
        let error_count = syntax_diags.len();
        tracing::debug!(uri = %uri, error_count, parse_us = parse_elapsed.as_micros() as u64, "publish_diagnostics: diagnostics from query");
        diagnostics.extend(syntax_diags.iter().map(syntax_diag_to_lsp));
    }
    // The transaction rules (AL-NL003/4) rebuild the resolved call graph,
    // which takes seconds in a project that loads dependency source
    // (journey-20) and blocks the next edit while it holds the file index.
    // Phase 1 keeps findings whose local evidence still matches and
    // `schedule_transaction_refresh` recomputes them once typing pauses.
    // Standard route checked: the call graph is cached per workspace
    // revision, and every edit moves the revision, so a cache alone does not
    // help the edit path.
    let state = server.diagnostic_publication_state();
    // Include the most recent transaction and compiler lists at send time
    // so a late native pass cannot undo a completed compiler pass.
    if !publish_if_current(
        &server.workspace,
        &server.client,
        &state,
        uri,
        &text,
        expected_client_version,
        if trigger == FileTrigger::Open {
            FilePass::Opened(diagnostics.clone())
        } else {
            FilePass::Native(diagnostics.clone())
        },
    )
    .await
    {
        tracing::debug!(
            uri = %uri,
            expected_client_version,
            "publish_diagnostics: document version changed during phase 1; skipping stale generation"
        );
        return;
    }

    // The queued project pass already includes the transaction rules.
    if trigger == FileTrigger::ProjectSave {
        return;
    }
    // Keep both phases in the document's cancellable task. A second edit
    // after the local report must still cancel this pending compiler pass.
    if let FileTrigger::Edit(deadline) = trigger {
        tokio::time::sleep_until(deadline).await;
    }
    schedule_transaction_refresh(server, uri, &text, expected_client_version).await;

    // The compiler already sees all project files and open overlays. An
    // initial open should not queue a duplicate compile in front of that
    // pass. Always publish native results first and release every lock
    // before waiting. A failed pass or a later open still needs its own run.
    if trigger == FileTrigger::Open && project_scope(&server.workspace).await {
        drop(server.project_semantic_running.lock().await);
        if server.session.is_cancelled()
            || !document_snapshot_is_current(server, uri, &text, expected_client_version)
            || compiled_buffer_is_current(server, uri, &text).await
        {
            return;
        }
    }

    let semantic_diags = {
        let Ok(_slot) = server.semantic_slots.acquire().await else {
            return;
        };
        if server.session.is_cancelled()
            || !document_snapshot_is_current(server, uri, &text, expected_client_version)
        {
            return;
        }
        run_semantic_analysis(server, uri, &text).await
    };
    if server.session.is_cancelled() {
        return;
    }
    if !document_snapshot_is_current(server, uri, &text, expected_client_version) {
        tracing::debug!(
            uri = %uri,
            expected_client_version,
            "publish_diagnostics: document version changed during semantic analysis; skipping stale phase 2"
        );
        return;
    }
    // No pass ran (no toolchain, or the bridge is not up): phase 1 already
    // shows the last results, which stay.
    let Some(semantic_diags) = semantic_diags else {
        return;
    };
    // The workspace may have acquired app.json or indexed another file
    // since the open. Merging a late compiler response into the original
    // native list would erase newer project findings on this document.
    if server.workspace.generation_revision() != native_revision {
        diagnostics = native_diagnostics(server, uri, NativePass::Fast)
            .await
            .iter()
            .map(syntax_diag_to_lsp)
            .collect();
    }
    // The native pass can run before the toolchain is found, when no native
    // rule is silenced yet. By phase 2 the compiler pass has run, so the rules
    // its analyzers cover are dropped here.
    let config = server.workspace.config.read().await.clone();
    let config = native_lint_config(&server.workspace, config).await;
    drop_silenced_native_rules(&mut diagnostics, &config);
    // An empty result also replaces the previous compiler findings.
    publish_if_current(
        &server.workspace,
        &server.client,
        &state,
        uri,
        &text,
        expected_client_version,
        FilePass::Compiler(diagnostics, semantic_diags),
    )
    .await;
}

async fn record_project_publication_of(
    workspace: &al_workspace::Workspace,
    published: &tokio::sync::Mutex<std::collections::HashSet<Url>>,
    uri: &Url,
    has_diagnostics: bool,
) {
    if workspace.config.read().await.diagnostics_scope
        != al_project::config::DiagnosticsScope::Project
    {
        return;
    }
    let mut published = published.lock().await;
    if has_diagnostics {
        published.insert(uri.clone());
    } else {
        published.remove(uri);
    }
}

/// Quiet time before the call graph pass runs for a document.
const TRANSACTION_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Recompute the document's transaction findings after `TRANSACTION_DEBOUNCE`
/// and publish the file again when they changed. A newer call for the same
/// document replaces a pending one, so a typing burst runs the pass once.
async fn schedule_transaction_refresh(
    server: &AlServer,
    uri: &Url,
    text: &Arc<String>,
    client_version: i32,
) {
    let workspace = Arc::clone(&server.workspace);
    let client = server.client.clone();
    let state = server.diagnostic_publication_state();
    let (uri_task, text) = (uri.clone(), Arc::clone(text));
    let mut tasks = server.transaction_tasks.lock().await;
    // An older publisher may resume here after a newer edit queued its refresh.
    if !snapshot_is_current(&workspace, uri, &text, client_version) {
        return;
    }
    tasks.retain(|_, handle| !handle.is_finished());
    if let Some(old) = tasks.remove(uri) {
        old.abort();
    }
    let handle = tokio::spawn(crate::server::cancel::cancellable(async move {
        // A different open file can invalidate this pass without scheduling
        // a replacement for this URI. Reuse its cancellation slot and wait
        // for a quiet revision before retrying the graph.
        let mut retry = false;
        loop {
            let waiting = workspace.generation_revision();
            tokio::time::sleep(TRANSACTION_DEBOUNCE).await;
            if state.session.is_cancelled()
                || !snapshot_is_current(&workspace, &uri_task, &text, client_version)
            {
                return;
            }
            let revision = workspace.generation_revision();
            if retry {
                if project_scope(&workspace).await {
                    return;
                }
                if revision != waiting {
                    continue;
                }
            }
            retry = true;
            let transaction: Vec<Diagnostic> =
                native_diagnostics_of(&workspace, &uri_task, NativePass::Transaction)
                    .await
                    .iter()
                    .map(syntax_diag_to_lsp)
                    .collect();
            if state.session.is_cancelled()
                || !snapshot_is_current(&workspace, &uri_task, &text, client_version)
            {
                return;
            }
            let unchanged = state
                .session
                .transaction_cache
                .lock()
                .await
                .get(&uri_task)
                .map_or(transaction.is_empty(), |old| {
                    old.visible() == Some(transaction.as_slice())
                });
            if workspace.generation_revision() != revision {
                continue;
            }
            if unchanged {
                return;
            }
            let mut native: Vec<Diagnostic> =
                native_diagnostics_of(&workspace, &uri_task, NativePass::Fast)
                    .await
                    .iter()
                    .map(syntax_diag_to_lsp)
                    .collect();
            let config = workspace.config.read().await.clone();
            let config = native_lint_config(&workspace, config).await;
            drop_silenced_native_rules(&mut native, &config);
            if publish_if_current(
                &workspace,
                &client,
                &state,
                &uri_task,
                &text,
                client_version,
                FilePass::Transactions(native, transaction, revision),
            )
            .await
                || workspace.generation_revision() == revision
            {
                return;
            }
        }
    }));
    tasks.insert(uri.clone(), handle);
}

/// A refresh replaces only the component it recomputed. The other
/// components come from the latest published state under the send lock.
enum FilePass {
    Opened(Vec<Diagnostic>),
    Native(Vec<Diagnostic>),
    Compiler(Vec<Diagnostic>, Box<FileCompilation>),
    Transactions(Vec<Diagnostic>, Vec<Diagnostic>, u64),
}

/// Publish `diagnostics` for `uri` only while the document still holds `text`
/// at `client_version`.
///
/// `diagnostic_publication` spans the check and the publish. `did_close`
/// closes the document and then sends its clear through `publish_clear`,
/// which takes the same lock, so a publish that passes the check here reaches
/// the client before that clear and can never land after it as a ghost on a
/// closed document. The check alone left a window in which a close on
/// another worker thread ran between the check and the send.
async fn publish_if_current(
    workspace: &al_workspace::Workspace,
    client: &tower_lsp::Client,
    state: &DiagnosticPublicationState,
    uri: &Url,
    text: &Arc<String>,
    client_version: i32,
    pass: FilePass,
) -> bool {
    // Collect outside the send lock, only for files with transaction findings.
    // The snapshot check below guards both cache mutation and publication.
    let lookup = match &pass {
        FilePass::Native(_) => state
            .session
            .transaction_cache
            .lock()
            .await
            .get(uri)
            .map(CachedTransactions::lookup),
        FilePass::Transactions(_, findings, _) => Some(TransactionLookup::positions(findings)),
        _ => None,
    };
    let anchors = if let Some(sites) = lookup {
        transaction_anchors(workspace, uri, text, sites).await
    } else {
        None
    };
    let mut publication = workspace.diagnostic_publication.lock().await;
    if state.session.is_cancelled() || !snapshot_is_current(workspace, uri, text, client_version) {
        return false;
    }
    let mut diagnostics = match pass {
        FilePass::Opened(native) => {
            if state.initial_pass.upgrade().is_some_and(|pass| {
                pass.acknowledge_open(
                    &publication,
                    uri,
                    text,
                    client_version,
                    workspace.generation_revision(),
                    &native,
                )
            }) {
                return true;
            }
            // A new buffer can reuse the previous version and text. Its
            // first report acknowledges didOpen. Reset only after checking
            // this snapshot, without clearing the previous compiler list.
            publication.forget(uri.as_str());
            native
        }
        FilePass::Native(native) => {
            if let Some(anchors) = anchors {
                if let Some(old) = state.session.transaction_cache.lock().await.get_mut(uri) {
                    // A graph pass for this buffer may have replaced the list
                    // while we were checking the previous set of positions.
                    if !snapshot_is_current(workspace, uri, text, client_version) {
                        return false;
                    }
                    old.retain_supported(text, anchors);
                }
            }
            native
        }
        FilePass::Compiler(native, output) => {
            // Config changes clear the compiler cache. Check *after* taking
            // its lock so an older pass cannot refill it after a clear.
            let mut cache = state.semantic_cache.lock().await;
            if !output.is_current(workspace, &state.session).await
                || !snapshot_is_current(workspace, uri, text, client_version)
            {
                return false;
            }
            let deferred = cache.remove(uri).and_then(|old| old.deferred);
            cache.insert(
                uri.clone(),
                CachedSemanticDiagnostics {
                    diagnostics: output.diagnostics,
                    compiled_buffer: None,
                    deferred,
                },
            );
            native
        }
        FilePass::Transactions(native, diagnostics, revision) => {
            let mut cache = state.session.transaction_cache.lock().await;
            if workspace.generation_revision() != revision
                || !snapshot_is_current(workspace, uri, text, client_version)
            {
                return false;
            }
            cache.insert(
                uri.clone(),
                CachedTransactions::verified(text, diagnostics, anchors),
            );
            native
        }
    };
    let checked = if let Some(cached) = state.session.transaction_cache.lock().await.get(uri) {
        if let Some(visible) = cached.visible() {
            diagnostics.extend_from_slice(visible);
        }
        true
    } else {
        false
    };
    if let Some(cached) = state.semantic_cache.lock().await.get_mut(uri) {
        diagnostics.extend(
            cached
                .pending(workspace.generation_revision(), !checked)
                .iter()
                .map(syntax_diag_to_lsp),
        );
        merge_semantic(&mut diagnostics, &cached.diagnostics);
    }
    // didChange can advance the document while we wait for the cache.
    // Never combine native diagnostics and compiler ranges from two versions.
    if state.session.is_cancelled() || !snapshot_is_current(workspace, uri, text, client_version) {
        return false;
    }
    record_project_publication_of(
        workspace,
        &state.published_uris,
        uri,
        !diagnostics.is_empty(),
    )
    .await;
    // An unchanged phase 2 or project refresh should not make the editor
    // rebuild the same diagnostics. The version is part of the fingerprint,
    // so even identical text after an edit receives the new version.
    send_report(
        client,
        &mut publication,
        uri,
        diagnostics,
        Some(client_version),
    )
    .await;
    true
}

/// Clear `uri`'s diagnostics after its document was closed, under
/// `diagnostic_publication`, so no publish checked before the close lands
/// after the clear.
pub(crate) async fn publish_clear(
    workspace: &al_workspace::Workspace,
    client: &tower_lsp::Client,
    uri: Url,
) {
    let mut publication = workspace.diagnostic_publication.lock().await;
    publication.forget(uri.as_str());
    client.publish_diagnostics(uri, Vec::new(), None).await;
}

fn document_snapshot_is_current(
    server: &AlServer,
    uri: &Url,
    expected_text: &Arc<String>,
    expected_client_version: i32,
) -> bool {
    snapshot_is_current(
        &server.workspace,
        uri,
        expected_text,
        expected_client_version,
    )
}

/// Whether the open document at `uri` is still `expected_text` at
/// `expected_client_version`.
pub(crate) fn snapshot_is_current(
    workspace: &al_workspace::Workspace,
    uri: &Url,
    expected_text: &Arc<String>,
    expected_client_version: i32,
) -> bool {
    workspace
        .documents
        .get_text_and_client_version(uri)
        .is_some_and(|(current_text, current_version)| {
            current_version == expected_client_version && Arc::ptr_eq(&current_text, expected_text)
        })
}

/// The buffer version alone cannot identify compiler output. A settings
/// change or package refresh can invalidate it without changing the buffer.
struct FileCompilation {
    /// Only a file compiled with the project's other buffers depends on
    /// their declarations. A standalone symbol document has no such input.
    project_revision: Option<u64>,
    packages: u64,
    config: al_project::config::AlConfig,
    diagnostics: Vec<Diagnostic>,
}

impl FileCompilation {
    async fn is_current(
        &self,
        workspace: &al_workspace::Workspace,
        session: &LspSessionState,
    ) -> bool {
        let current = workspace.config.read().await;
        workspace.package_revision() == self.packages
            && !self
                .project_revision
                .is_some_and(|revision| session.compiler_inputs_changed_since(revision))
            && super::lsp::same_settings(&current, &self.config)
    }
}

/// Shared between the pull request and the second phase of push diagnostics.
async fn run_semantic_analysis(
    server: &AlServer,
    uri: &Url,
    text: &str,
) -> Option<Box<FileCompilation>> {
    server.refresh_trust().await;
    let workspace = &server.workspace;
    let enabled = {
        let config = workspace.config.read().await;
        config.enable_code_analysis && config.background_code_analysis
    };
    let ready = if enabled {
        Some(server.await_semantic_workspace().await)
    } else {
        None
    };
    if server.session.is_cancelled() {
        return None;
    }
    // Capture the inputs after initialization has installed the first
    // package generation. A disabled compiler still replaces earlier errors.
    let (config, packages) = {
        let config = workspace.config.read().await;
        (config.clone(), workspace.package_revision())
    };
    let mut output = Box::new(FileCompilation {
        packages,
        config,
        project_revision: None,
        diagnostics: Vec::new(),
    });
    if output.config.enable_code_analysis && output.config.background_code_analysis {
        output.diagnostics = match ready? {
            Ok(()) => analyze_file(server, uri, text, &mut output).await?,
            Err(error) => vec![semantic_pipeline_diagnostic(format!(
                "Microsoft semantic analysis could not start because workspace initialization failed: {error}"
            ))],
        };
    }
    Some(output)
}

async fn analyze_file(
    server: &AlServer,
    uri: &Url,
    text: &str,
    output: &mut FileCompilation,
) -> Option<Vec<Diagnostic>> {
    let analyzer_config = &output.config;
    let file_path = match uri.to_file_path() {
        Ok(path) => path,
        Err(()) => {
            return Some(vec![semantic_pipeline_diagnostic(format!(
                "Microsoft semantic analysis requires a local file URI, got {uri}"
            ))]);
        }
    };
    let project = server.workspace.project.read().await.clone();
    let project_root = project
        .as_ref()
        .map(|project| project.root.clone())
        .or_else(|| file_path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let package_cache = analyzer_config
        .package_cache_path
        .clone()
        .or_else(|| project.as_ref().map(|project| project.packages_dir.clone()))
        .unwrap_or_else(|| project_root.join(".alpackages"));
    let configured_analyzers = analyzer_config.effective_code_analyzers(&project_root);

    // The bridge starts from this toolchain, so without one there is no pass.
    let toolchain = server.workspace.toolchain.read().await.clone()?;
    let analyzers = match server
        .resolve_analyzers(
            configured_analyzers,
            project_root,
            analyzer_config.assembly_probing_paths.clone(),
            toolchain.analyzers.clone(),
        )
        .await
    {
        Ok(analyzers) => analyzers,
        Err(error) => return Some(vec![semantic_pipeline_diagnostic(error)]),
    };

    // An aborted pass makes no bridge call: the call would run to the end in
    // the runtime for a result nobody reads.
    if crate::server::cancel::is_cancelled() {
        return None;
    }
    let guard = al_workspace::analysis_bridge(&server.workspace).await?;
    let bridge = guard.as_ref()?;
    let bridge_generation = bridge.generation();

    // Inside its project, the file is compiled with the project's other files
    // and dependencies. A file outside it (a rendered symbol file, for one) is
    // compiled alone.
    let revision = server.workspace.generation_revision();
    let project_context =
        al_workspace::semantic_project_context(&server.workspace, &file_path).await;
    let (project_root, open_documents) = match project_context {
        Some(context) => {
            output.project_revision = Some(revision);
            (Some(context.root), context.open_documents)
        }
        None => (None, Vec::new()),
    };

    let req = crate::semantic::AnalyzeRequest {
        file: file_path,
        source: text.to_string(),
        analyzers,
        package_cache,
        project_root,
        open_documents,
    };

    let semantic_start = std::time::Instant::now();
    let outcome = bridge.analyze(req).await;
    // Release the bridge read guard before anything below takes the bridge
    // lock again. tokio's RwLock is fair: a second read from this task queues
    // behind a restart or shutdown writer, which in turn waits for this
    // task's first read to end.
    drop(guard);
    match outcome {
        Ok(results) => {
            let semantic_elapsed = semantic_start.elapsed();
            tracing::debug!(uri = %uri, count = results.len(), elapsed_us = semantic_elapsed.as_micros() as u64, "semantic analysis complete");
            results
                .iter()
                .map(semantic_to_diagnostic)
                .collect::<Vec<_>>()
                .into()
        }
        Err(error) => {
            if server.session.is_cancelled() {
                return None;
            }
            // Waiting behind another call, or the short pause after a
            // timeout: the bridge is fine, and the last results stay.
            if matches!(
                &error,
                crate::semantic::SemanticError::Busy(_)
                    | crate::semantic::SemanticError::Cooldown(_)
            ) {
                tracing::debug!(uri = %uri, %error, "semantic analysis deferred");
                return None;
            }
            let semantic_elapsed = semantic_start.elapsed();
            tracing::warn!(uri = %uri, %error, elapsed_us = semantic_elapsed.as_micros() as u64, "semantic analysis failed");

            // For persistent-failure states (Timeout / Poisoned), surface a
            // user-visible window/showMessage(WARNING) so the user knows the
            // semantic pipeline is broken. Throttle to once per session via
            // `should_report_semantic_failure` so opening many files with a
            // poisoned bridge does not spam the editor.
            // Cooldown is transient, so the user is not told about it. A
            // timeout leaves the call running in the runtime, which a restart
            // cannot stop. A poisoned host is replaced by a new bridge value.
            let restart = if al_workspace::restart_can_help(&error) {
                match al_workspace::restart_bridge_if_current(&server.workspace, bridge_generation)
                    .await
                {
                    Ok(()) => "The bridge was restarted.".to_string(),
                    Err(restart_error) => {
                        tracing::warn!(error = %restart_error, "semantic bridge restart failed");
                        format!("The bridge could not be restarted: {restart_error}.")
                    }
                }
            } else {
                String::new()
            };
            let message = match &error {
                crate::semantic::SemanticError::Timeout(_) => Some(format!(
                    "AL semantic analysis failed: {error}. The bridge is still running that call. Semantic results come back when it ends. Restart the language server if they do not."
                )),
                error if al_workspace::restart_can_help(error) => Some(format!(
                    "AL semantic analysis failed: {error}. {restart}"
                )),
                _ => None,
            };
            if let Some(message) = message {
                if server.should_report_semantic_failure() {
                    if let Some(sink) = server.workspace.notify_sink.get() {
                        sink(&message);
                    }
                }
            }
            Some(vec![semantic_pipeline_diagnostic(format!(
                "Microsoft semantic analysis failed: {error}"
            ))])
        }
    }
}

/// Progress is optional. Neither an unanswered client request nor a slow
/// status bar may delay compiler findings, an edit or the next project pass.
struct ProjectProgress(Option<oneshot::Sender<String>>);

impl ProjectProgress {
    fn begin(server: &AlServer) -> Self {
        if !server
            .work_done_progress
            .load(std::sync::atomic::Ordering::Relaxed)
            || server.session.is_cancelled()
        {
            return Self(None);
        }

        // tower-lsp 0.20 keeps the sender for a client request even if the
        // waiting future is dropped. A late reply to a timed-out create then
        // panics inside Pending::insert. Let one task own the entire exchange,
        // independent of the pass, and bound unanswered requests to one.
        let Ok(permit) = Arc::clone(&server.project_progress).try_lock_owned() else {
            return Self(None);
        };
        let (finish, mut finished) = oneshot::channel();
        let client = server.client.clone();
        let session = server.session.clone();
        tokio::spawn(async move {
            let _permit = permit;
            // A fast pass needs no status bar and no round trip to the editor.
            tokio::select! {
                biased;
                _ = session.until_cancelled() => return,
                _ = &mut finished => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
            }
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let token = NumberOrString::String(format!(
                "al-project-analysis-{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            // Once sent, always drain the reply, even during shutdown.
            let created = client
                .send_request::<request::WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
                    token: token.clone(),
                })
                .await;
            if created.is_err() || session.is_cancelled() {
                return;
            }
            client
                .send_notification::<notification::Progress>(ProgressParams {
                    token: token.clone(),
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(
                        WorkDoneProgressBegin {
                            title: "AL compiler".to_string(),
                            cancellable: Some(false),
                            message: Some("Analyzing the project".to_string()),
                            percentage: None,
                        },
                    )),
                })
                .await;
            // Dropping an interrupted pass also ends a visible indicator.
            let message = finished.await.ok();
            if !session.is_cancelled() {
                client
                    .send_notification::<notification::Progress>(ProgressParams {
                        token,
                        value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(
                            WorkDoneProgressEnd { message },
                        )),
                    })
                    .await;
            }
        });
        Self(Some(finish))
    }

    fn end(self, message: impl Into<String>) {
        if let Some(finish) = self.0 {
            let _ = finish.send(message.into());
        }
    }
}

/// A full live analysis and its pre-index preview must select exactly the
/// same analyzers and package folder. Resolve relative paths through the
/// project's configured package selection, as the workspace loader does.
async fn project_request(
    server: &AlServer,
    project: &al_project::project::AlProject,
    toolchain: &al_project::toolchain::AlToolchain,
    snapshot: &CompilationSnapshot,
) -> Option<crate::semantic::AnalyzeProjectRequest> {
    let config = &snapshot.config;
    let analyzers = server
        .resolve_analyzers(
            config.effective_code_analyzers(&project.root),
            project.root.clone(),
            config.assembly_probing_paths.clone(),
            toolchain.analyzers.clone(),
        )
        .await
        .ok()?;
    Some(crate::semantic::AnalyzeProjectRequest {
        open_documents: al_workspace::project_open_documents(
            snapshot.inputs.values().filter_map(|input| {
                let (text, _) = input.document.as_ref()?;
                Some((input.path.clone()?, Arc::clone(text)))
            }),
            &project.root,
            Path::new(""),
        ),
        project_root: project.root.clone(),
        package_cache: project.packages_dir.clone(),
        analyzers,
    })
}

pub(super) fn project_analysis_enabled(config: &al_project::config::AlConfig) -> bool {
    config.diagnostics_scope == al_project::config::DiagnosticsScope::Project
        && config.enable_code_analysis
        && config.background_code_analysis
}

impl StartupPass {
    pub(crate) fn new(
        server: &Arc<AlServer>,
        ready: Arc<tokio::sync::watch::Sender<Option<bool>>>,
    ) -> Self {
        Self {
            server: Arc::downgrade(server),
            ready,
            previewed: std::sync::Mutex::default(),
        }
    }

    /// The versioned preview can beat didOpen's native pass. In that case
    /// the editor already has both lists, so a native-only send would drop
    /// the compiler warnings. A fresh open still needs an acknowledgement.
    fn acknowledge_open(
        &self,
        sent: &al_workspace::SentDiagnostics,
        uri: &Url,
        text: &Arc<String>,
        version: i32,
        revision: u64,
        native: &[Diagnostic],
    ) -> bool {
        let mut previews = self
            .previewed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(Preview {
            payload,
            tab: Some(tab),
        }) = previews.get_mut(uri)
        else {
            return false;
        };
        if tab.acknowledged
            || tab.revision != revision
            || !tab.same_buffer(text, version)
            || tab.native != native
            || !sent.is_sent(uri.as_str(), *payload)
        {
            return false;
        }
        tab.acknowledged = true;
        true
    }

    /// Display a previously verified set while the real project index is still
    /// being parsed. Never populate the compiler cache from this preview: only
    /// the subsequent indexed pass can reuse the data for requests and edits.
    pub(crate) async fn show_while_indexing(&self, project: &al_project::project::AlProject) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let server = server.as_ref();
        let workspace = &server.workspace;
        let config = workspace.config.read().await.clone();
        if !project_analysis_enabled(&config) || server.session.is_cancelled() {
            return;
        }
        let Some(toolchain) = workspace.toolchain.read().await.clone() else {
            return;
        };
        server.refresh_trust().await;
        self.show_verified(server, &project.root, config, |snapshot| {
            let toolchain = toolchain.clone();
            async move {
                let request = project_request(server, project, &toolchain, &snapshot).await?;
                let config = snapshot.config.clone();
                let previous = tokio::task::spawn_blocking(move || {
                    al_workspace::CompilerResults::read_before_index(
                        &request,
                        &config,
                        &toolchain,
                        &al_protocol::identity::current_identity().build,
                    )
                })
                .await
                .ok()??;
                Some((snapshot, previous))
            }
        })
        .await;
    }

    async fn show_verified<F>(
        &self,
        server: &AlServer,
        root: &Path,
        config: al_project::config::AlConfig,
        verify: impl Fn(CompilationSnapshot) -> F,
    ) where
        F: std::future::Future<
            Output = Option<(
                CompilationSnapshot,
                al_workspace::ProjectFindings<NativeDiagnostic>,
            )>,
        >,
    {
        let workspace = &server.workspace;
        let packages = workspace.package_revision();
        // Restoring a tab while we read the disk changes the generation even
        // for clean text. The usual read helper awaits readiness, too late
        // for a preview. Verify the new buffers once and let indexing win if
        // edits continue. A cache miss or a changed setting needs no retry.
        for _ in 0..2 {
            if server.session.is_cancelled() {
                return;
            }
            let Some(snapshot) =
                CompilationSnapshot::read(server, root, packages, config.clone()).await
            else {
                return;
            };
            let Some((snapshot, previous)) = verify(snapshot).await else {
                return;
            };
            if snapshot.revision == workspace.generation_revision() {
                snapshot.send_preview(server, previous, self).await;
                return;
            }
        }
    }

    fn has_preview(&self) -> bool {
        !self
            .previewed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Cold startup has no verified compiler results to display. While
    /// packages load, use only the local syntax and lint of closed files.
    /// The staged index stays private and a failed scan can withdraw these
    /// reports through the same path as a verified preview.
    pub(super) async fn show_scanned_files(
        &self,
        root: &Path,
        disk_revision: u64,
        scanned: oneshot::Receiver<Vec<al_workspace::IndexedFile>>,
    ) {
        if self.has_preview() {
            return;
        }
        let Ok(files) = scanned.await else { return };
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let workspace = &server.workspace;
        let config = workspace.config.read().await.clone();
        if config.diagnostics_scope != al_project::config::DiagnosticsScope::Project
            || server.session.is_cancelled()
        {
            return;
        }
        let Some(mut native) = local_reports(workspace, files, &config, Some(root)).await else {
            return;
        };
        // A clean tab restore can change the workspace revision while the
        // scan runs. Disk changes invalidate it, open tabs own their text.
        let snapshot = {
            let _generation = workspace.generation_lock.read().await;
            if !server.init_controls.scan_is_current(disk_revision) {
                return;
            }
            CompilationSnapshot {
                revision: workspace.generation_revision(),
                packages: workspace.package_revision(),
                config,
                inputs: Default::default(),
            }
        };
        native.retain(|path, _| {
            Url::from_file_path(path)
                .is_ok_and(|uri| !is_cache_path(&uri) && !workspace.documents.contains(&uri))
        });
        if !native.is_empty() {
            let findings = al_workspace::ProjectFindings {
                compiler: Vec::new(),
                native,
            };
            snapshot.send_preview(&server, findings, self).await;
        }
    }

    /// A native publish replaces the entire diagnostic list. If the editor
    /// has already seen a verified preview, let the indexed pass restore or
    /// reject it before publishing again. Otherwise show file-local errors
    /// immediately, without waiting for the compiler or for cross-file checks.
    pub(crate) async fn prepare_initial_publish(&self, restored: &mut oneshot::Receiver<()>) {
        if self.has_preview() {
            // A skipped or cancelled compiler pass drops the sender. Either
            // outcome lets the native pass proceed with the current inputs.
            let _ = restored.await;
            return;
        }
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let workspace = &server.workspace;
        let (files, mut snapshot) = {
            let _generation = workspace.generation_lock.read().await;
            let config = workspace.config.read().await.clone();
            if server.session.is_cancelled()
                || config.diagnostics_scope != al_project::config::DiagnosticsScope::Project
                || !config.enable_native_lint
            {
                return;
            }
            // The ordinary project pass owns errors, retries and clears.
            let Ok(ProjectSnapshot { files, inputs }) =
                take_project_snapshot(workspace, &server.workspace_diagnostic_uris, None).await
            else {
                return;
            };
            let snapshot = CompilationSnapshot {
                revision: workspace.generation_revision(),
                packages: workspace.package_revision(),
                config,
                inputs,
            };
            (files, snapshot)
        };
        let Some(local) = local_reports(workspace, files, &snapshot.config, None).await else {
            return;
        };
        if !super::lsp::same_settings(&*workspace.config.read().await, &snapshot.config) {
            return;
        }
        // An open tab has its own publisher and can differ from the disk.
        // Never send a partial report in place of an existing one.
        snapshot.inputs.retain(|uri, input| {
            input.document.is_none()
                && !is_cache_path(uri)
                && input
                    .path
                    .as_ref()
                    .is_some_and(|path| local.contains_key(path))
        });
        snapshot.publish_previous(&server, &local).await;
    }

    /// A failed scan may withdraw only its own provisional reports. An
    /// open file might have received a new result since the preview.
    pub(crate) async fn discard_preview(&self) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let reports = std::mem::take(
            &mut *self
                .previewed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (uri, preview) in reports {
            let mut sent = server.workspace.diagnostic_publication.lock().await;
            if server.session.is_cancelled() {
                return;
            }
            if !sent.is_sent(uri.as_str(), preview.payload) {
                continue;
            }
            if let Some(tab) = preview.tab {
                let current = server.workspace.documents.get_text_and_client_version(&uri);
                if !current.is_some_and(|(text, version)| tab.same_buffer(&text, version)) {
                    continue;
                }
                if tab.acknowledged && !tab.native.is_empty() {
                    send_report(
                        &server.client,
                        &mut sent,
                        &uri,
                        tab.native,
                        Some(tab.version),
                    )
                    .await;
                    continue;
                }
            }
            server.workspace_diagnostic_uris.lock().await.remove(&uri);
            sent.forget(uri.as_str());
            server
                .client
                .publish_diagnostics(uri, Vec::new(), None)
                .await;
        }
    }
}

/// Compile and analyze the whole project in the background and store each
/// file's compiler and analyzer findings, then republish the project.
///
/// The per-file pass covers open files only. This pass gives every other file
/// the findings a build reports, as the Problems list of VS Code shows them.
/// It runs only with `diagnosticsScope: "project"`. An open file whose text
/// changed after the pass read it keeps its own newer findings.
/// Returns true when the project reports were published. A save uses
/// that answer to fall back to per-file analysis if the project pass failed.
pub(crate) async fn run_project_semantic_analysis(
    server: &AlServer,
    startup: Option<oneshot::Sender<()>>,
) -> bool {
    server.refresh_trust().await;
    let config = server.workspace.config.read().await.clone();
    if !project_analysis_enabled(&config) {
        return false;
    }
    if server.await_semantic_workspace().await.is_err() || server.session.is_cancelled() {
        return false;
    }
    let packages = server.workspace.package_revision();
    let Some(project) = server.workspace.project.read().await.clone() else {
        return false;
    };
    let Some(toolchain) = server.workspace.toolchain.read().await.clone() else {
        return false;
    };
    let Some(snapshot) = CompilationSnapshot::read(server, &project.root, packages, config).await
    else {
        return false;
    };
    // The per-file pass reports broken analyzer settings on the open file.
    let Some(request) = project_request(server, &project, &toolchain, &snapshot).await else {
        return false;
    };

    let started = std::time::Instant::now();
    let progress = ProjectProgress::begin(server);
    // Run the compiler on every start. Reading a previous compilation must
    // neither hold the bridge lock nor serialize startup behind disk I/O.
    let previous = async {
        let saved = snapshot
            .previous_results(
                server,
                request.clone(),
                toolchain.clone(),
                startup.is_some(),
            )
            .await;
        // Release native publication here, while the live compiler can
        // still be busy. The join below also waits for the compilation.
        if let Some(restored) = startup {
            let _ = restored.send(());
        }
        saved
    };
    let compiler = async {
        let guard = al_workspace::analysis_bridge(&server.workspace).await?;
        let bridge = guard.as_ref()?;
        Some((
            bridge.generation(),
            bridge.analyze_project(request.clone()).await,
        ))
    };
    let (saved, outcome) = tokio::join!(previous, compiler);
    let Some((bridge_generation, outcome)) = outcome else {
        progress.end("The AL compiler is not available.");
        return false;
    };
    let entries = match outcome {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, "project semantic analysis failed");
            progress.end("The AL compiler pass failed. See the log.");
            // Restarted for the same errors as in the per-file pass.
            if al_workspace::restart_can_help(&error) {
                if let Err(restart_error) =
                    al_workspace::restart_bridge_if_current(&server.workspace, bridge_generation)
                        .await
                {
                    tracing::warn!(error = %restart_error, "semantic bridge restart failed");
                }
            }
            return false;
        }
    };
    if !snapshot.apply(server, &entries, None).await {
        progress.end("AL project inputs changed.");
        return false;
    }
    progress.end(format!(
        "{} in {:.1} s",
        if entries.len() == 1 {
            "1 finding".to_string()
        } else {
            format!("{} findings", entries.len())
        },
        started.elapsed().as_secs_f64()
    ));
    tracing::info!(
        findings = entries.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "project semantic analysis complete"
    );

    // Retain the actual native pass used for the live publication. Running
    // it again for persistence can duplicate a workspace-sized computation.
    let mut native = NativeReports::new();
    let published = publish_workspace_and_collect(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Arc::clone(&server.semantic_diagnostic_cache),
        Arc::clone(&server.workspace_diagnostic_uris),
        None,
        &server.session,
        saved.as_ref().map(|_| &mut native),
    )
    .await;
    let Some(saved) = saved else { return published };
    if !published
        || server.workspace.generation_revision() != snapshot.revision
        || server.session.is_cancelled()
    {
        return published;
    }
    let config = snapshot.config;
    let index = Arc::clone(&server.workspace.file_index);
    let _ = tokio::task::spawn_blocking(move || {
        if al_workspace::CompilerResults::capture(
            &request,
            &config,
            &toolchain,
            &al_protocol::identity::current_identity().build,
            &index,
        )
        .as_ref()
            == Some(&saved)
        {
            if let Err(error) = saved.save_project(&entries, &native) {
                tracing::debug!(%error, "cannot save project compiler results");
            } else {
                tracing::debug!("saved project compiler results");
            }
        }
    })
    .await;
    published
}

/// Compiler results are valid only for the project settings, package set
/// and individual document snapshots that supplied the compiler's input.
struct CompilationSnapshot {
    revision: u64,
    packages: u64,
    config: al_project::config::AlConfig,
    inputs: std::collections::HashMap<Url, StagedInput>,
}

impl CompilationSnapshot {
    async fn read(
        server: &AlServer,
        root: &Path,
        packages: u64,
        config: al_project::config::AlConfig,
    ) -> Option<Self> {
        let workspace = &server.workspace;
        let _generation = workspace.generation_lock.read().await;
        if workspace.package_revision() != packages
            || !super::lsp::same_settings(&*workspace.config.read().await, &config)
        {
            return None;
        }
        let mut inputs = std::collections::HashMap::new();
        let paths: Vec<PathBuf> = workspace
            .file_index
            .files
            .iter()
            .map(|file| file.key().clone())
            .filter(|path| path.starts_with(root))
            .collect();
        for uri in paths
            .into_iter()
            .filter_map(|path| Url::from_file_path(path).ok())
            .chain(workspace.documents.open_uris())
        {
            if is_cache_path(&uri) || inputs.contains_key(&uri) {
                continue;
            }
            let Ok(path) = uri.to_file_path() else {
                continue;
            };
            if path.starts_with(root)
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
            {
                let input = StagedInput::read(workspace, Some(path), &uri);
                inputs.insert(uri, input);
            }
        }
        Some(Self {
            revision: workspace.generation_revision(),
            packages,
            config,
            inputs,
        })
    }

    async fn send_preview(
        &self,
        server: &AlServer,
        previous: al_workspace::ProjectFindings<NativeDiagnostic>,
        startup: &StartupPass,
    ) {
        let workspace = &server.workspace;
        let mut reports = previous.native;
        let mut compiler = std::collections::HashMap::<PathBuf, Vec<Diagnostic>>::new();
        for entry in previous.compiler {
            reports.entry(entry.file.clone()).or_default();
            compiler
                .entry(entry.file.clone())
                .or_default()
                .push(semantic_to_diagnostic(&entry));
        }
        if !super::lsp::same_settings(&*workspace.config.read().await, &self.config) {
            return;
        }
        let mut count = 0;
        for (path, native) in reports {
            let Ok(uri) = Url::from_file_path(&path) else {
                continue;
            };
            let started = self
                .inputs
                .get(&uri)
                .and_then(|input| input.document.as_ref());
            let mut diagnostics: Vec<_> = native.iter().map(syntax_diag_to_lsp).collect();
            let mut tab = started.map(|(text, version)| {
                Box::new(OpeningTab {
                    text: Arc::downgrade(text),
                    version: *version,
                    revision: self.revision,
                    native: diagnostics.clone(),
                    acknowledged: false,
                })
            });
            if let Some(entries) = compiler.get(&path) {
                merge_semantic(&mut diagnostics, entries);
            }
            if diagnostics.is_empty() {
                continue;
            }
            let mut sent = workspace.diagnostic_publication.lock().await;
            if server.session.is_cancelled()
                || workspace.generation_revision() != self.revision
                || workspace.package_revision() != self.packages
                || !project_scope(workspace).await
            {
                return;
            }
            let current = workspace.documents.get_text_and_client_version(&uri);
            if !project_result_is_current(started, current.as_ref()) {
                return;
            }
            // Never replace a live compiler answer, even an empty one.
            if tab.is_some()
                && server
                    .semantic_diagnostic_cache
                    .lock()
                    .await
                    .contains_key(&uri)
            {
                continue;
            }
            let version = started.map(|(_, version)| *version);
            // Register before awaiting the send: a faster index can cancel
            // this future at any await. The live publisher owns cleanup.
            if !server
                .workspace_diagnostic_uris
                .lock()
                .await
                .insert(uri.clone())
            {
                // An open tab may already have its fast native report. Only
                // add to the exact list the editor holds for this version.
                let Some(tab) = tab.as_mut() else { continue };
                if !payload_hash(&tab.native, version)
                    .is_some_and(|hash| sent.is_sent(uri.as_str(), hash))
                {
                    continue;
                }
                tab.acknowledged = true;
            }
            // The same fingerprint is also used by the live publisher, so
            // withdrawing a preview can never erase a different payload.
            if let Some(hash) =
                send_report(&server.client, &mut sent, &uri, diagnostics, version).await
            {
                startup
                    .previewed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(uri, Preview { payload: hash, tab });
            }
            count += 1;
        }
        tracing::info!(
            files = count,
            "displayed project diagnostics before indexing"
        );
    }

    async fn previous_results(
        &self,
        server: &AlServer,
        request: crate::semantic::AnalyzeProjectRequest,
        toolchain: al_project::toolchain::AlToolchain,
        startup: bool,
    ) -> Option<al_workspace::CompilerResults> {
        let config = self.config.clone();
        let index = Arc::clone(&server.workspace.file_index);
        let (saved, previous) = tokio::task::spawn_blocking(move || {
            let saved = al_workspace::CompilerResults::capture(
                &request,
                &config,
                &toolchain,
                &al_protocol::identity::current_identity().build,
                &index,
            )?;
            let previous = if startup {
                saved.load_project::<NativeDiagnostic>()
            } else {
                None
            };
            Some((saved, previous))
        })
        .await
        .ok()??;
        if let Some(previous) = previous {
            if (!previous.compiler.is_empty() || !previous.native.is_empty())
                && self
                    .apply(server, &previous.compiler, Some(&previous.native))
                    .await
            {
                tracing::info!(
                    findings = previous.compiler.len(),
                    native_files = previous.native.len(),
                    "restored project compiler results"
                );
                self.publish_previous(server, &previous.native).await;
            }
        }
        Some(saved)
    }

    /// Fill only gaps on startup. A native pass is already running in the
    /// background. Never replace a list it (or a newly edited buffer) sent,
    /// and never clear a file on the authority of yesterday's findings.
    async fn publish_previous(&self, server: &AlServer, native: &NativeReports) {
        let workspace = &server.workspace;
        for (uri, input) in &self.inputs {
            let Some(path) = &input.path else { continue };
            if input.source.is_none() {
                continue;
            }
            let mut sent = workspace.diagnostic_publication.lock().await;
            if server.session.is_cancelled()
                || workspace.generation_revision() != self.revision
                || workspace.package_revision() != self.packages
                || !project_scope(workspace).await
            {
                return;
            }
            if !input.is_current(workspace, uri)
                || server.workspace_diagnostic_uris.lock().await.contains(uri)
            {
                continue;
            }
            let mut diagnostics = native
                .get(path)
                .into_iter()
                .flatten()
                .map(syntax_diag_to_lsp)
                .collect::<Vec<_>>();
            if let Some(cached) = server.semantic_diagnostic_cache.lock().await.get(uri) {
                merge_semantic(&mut diagnostics, &cached.diagnostics);
            }
            if !diagnostics.is_empty() {
                send_report(
                    &server.client,
                    &mut sent,
                    uri,
                    diagnostics,
                    input.client_version(),
                )
                .await;
                server
                    .workspace_diagnostic_uris
                    .lock()
                    .await
                    .insert(uri.clone());
            }
        }
    }

    async fn apply(
        &self,
        server: &AlServer,
        entries: &[crate::semantic::DiagnosticEntry],
        restored_native: Option<&NativeReports>,
    ) -> bool {
        let restored = restored_native.is_some();
        let mut by_file: std::collections::HashMap<Url, Vec<Diagnostic>> =
            std::collections::HashMap::new();
        for entry in entries {
            if let Ok(uri) = Url::from_file_path(&entry.file) {
                by_file
                    .entry(uri)
                    .or_default()
                    .push(semantic_to_diagnostic(entry));
            }
        }
        let workspace = &server.workspace;
        let _generation = workspace.generation_lock.read().await;
        if server.session.is_cancelled()
            // A changed declaration can invalidate errors in untouched
            // callers. Keep the last verified list until the queued pass
            // replaces it. Body-only edits still get the first project pass.
            || (restored && workspace.generation_revision() != self.revision)
            || server.session.compiler_inputs_changed_since(self.revision)
            || workspace.package_revision() != self.packages
            || !super::lsp::same_settings(&*workspace.config.read().await, &self.config)
        {
            return false;
        }
        let mut cache = server.semantic_diagnostic_cache.lock().await;
        for (uri, input) in &self.inputs {
            // A previous run must never replace a fresh per-file answer,
            // including a successful compiler pass with no findings.
            if (restored && cache.contains_key(uri)) || !input.is_current(workspace, uri) {
                continue;
            }
            let diagnostics = by_file.remove(uri).unwrap_or_default();
            let deferred = match restored_native {
                Some(native) => input
                    .path
                    .as_ref()
                    .and_then(|path| native.get(path))
                    .and_then(|findings| DeferredTransactions::restored(self.revision, findings)),
                // A compiler pass can finish before the dependency source
                // index. It has no authority over native transaction rules.
                None => cache.remove(uri).and_then(|old| old.deferred),
            };
            if !restored || !diagnostics.is_empty() || deferred.is_some() {
                let compiled_buffer = input
                    .document
                    .as_ref()
                    .filter(|_| !restored)
                    .map(|(text, _)| Arc::downgrade(text));
                cache.insert(
                    uri.clone(),
                    CachedSemanticDiagnostics {
                        diagnostics,
                        compiled_buffer,
                        deferred,
                    },
                );
            }
        }
        true
    }
}

/// A client may reuse a version after close and reopen. The held Arc
/// distinguishes that new buffer from the one sent to the compiler.
fn project_result_is_current(
    started: Option<&(Arc<String>, i32)>,
    now: Option<&(Arc<String>, i32)>,
) -> bool {
    match (started, now) {
        (Some((before, version)), Some((after, current))) => {
            version == current && Arc::ptr_eq(before, after)
        }
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
fn resolve_semantic_analyzer_entries(
    configured: &[String],
    project_root: &Path,
    assembly_probing_paths: &[PathBuf],
    toolchain: &al_project::toolchain::AnalyzerPaths,
) -> Result<Vec<String>, String> {
    resolve_semantic_analyzer_entries_reporting(
        configured,
        project_root,
        assembly_probing_paths,
        toolchain,
    )
    .0
}

/// The analyzer paths for `configured`, and whether the search made the
/// trust decision (a read of the repository's settings files and a hash of
/// its analyzer folders).
pub(crate) fn resolve_semantic_analyzer_entries_reporting(
    configured: &[String],
    project_root: &Path,
    assembly_probing_paths: &[PathBuf],
    toolchain: &al_project::toolchain::AnalyzerPaths,
) -> (Result<Vec<String>, String>, bool) {
    let search =
        al_project::analyzers::CustomAnalyzerSearch::new(project_root, assembly_probing_paths);
    let result = configured
        .iter()
        .map(|entry| {
            // The bridge gets absolute paths only. A built-in name is the
            // toolchain's file and is never looked up anywhere else.
            if let Some(path) = al_project::analyzers::builtin_analyzer_path(toolchain, entry) {
                return path
                    .canonicalize()
                    .ok()
                    .filter(|path| path.is_file())
                    .map(|path| path.display().to_string())
                    .ok_or_else(|| {
                        format!(
                            "Requested built-in analyzer '{entry}' is not installed at {}",
                            path.display()
                        )
                    });
            }
            search
                .resolve(entry)
                .map_err(|error| error.to_string())?
                .map(|path| path.display().to_string())
                .ok_or_else(|| {
                    format!(
                        "Requested analyzer '{entry}' could not be found in the project, probing paths, NuGet cache, or common editor extension locations"
                    )
                })
        })
        .collect();
    (result, search.made_decision())
}

fn semantic_pipeline_diagnostic(message: String) -> Diagnostic {
    Diagnostic {
        range: Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 0,
                character: 0,
            },
        },
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String("AL-SEMANTIC".to_string())),
        source: Some("al-analyzer".to_string()),
        message,
        ..Default::default()
    }
}

/// Convert a transport-agnostic `SyntaxDiagnostic` to an LSP `Diagnostic`.
///
/// `SyntaxDiagnostic.range` already carries UTF-16 code unit columns — the
/// `queries::diagnostics::ts_range_to_query_range` helper runs `byte_col_to_utf16_col`
/// at the query layer. This is a thin shim that maps the already-converted
/// `queries::Range` to LSP `Range` without re-walking the source.
pub(crate) fn syntax_diag_to_lsp(
    diag: &al_analysis::queries::diagnostics::SyntaxDiagnostic,
) -> Diagnostic {
    use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;

    let severity = match diag.severity {
        SyntaxDiagnosticSeverity::Error => DiagnosticSeverity::ERROR,
        SyntaxDiagnosticSeverity::Warning => DiagnosticSeverity::WARNING,
        SyntaxDiagnosticSeverity::Info => DiagnosticSeverity::INFORMATION,
        SyntaxDiagnosticSeverity::Hint => DiagnosticSeverity::HINT,
    };

    Diagnostic {
        range: Range {
            start: Position {
                line: diag.range.start.line,
                character: diag.range.start.character,
            },
            end: Position {
                line: diag.range.end.line,
                character: diag.range.end.character,
            },
        },
        severity: Some(severity),
        code: Some(NumberOrString::String(diag.code.clone())),
        source: Some(diag.source.clone()),
        message: diag.message.clone(),
        ..Default::default()
    }
}

/// Convert a tree-sitter syntax error to an LSP Diagnostic.
///
/// `source` is the full file content as bytes, needed to convert tree-sitter byte-offset
/// columns to LSP UTF-16 code unit columns.
pub fn syntax_error_to_diagnostic(err: &al_syntax::SyntaxError, source: &[u8]) -> Diagnostic {
    Diagnostic {
        range: crate::syntax_lsp::ts_range_to_lsp(&err.range, source),
        severity: Some(DiagnosticSeverity::ERROR),
        // One mapping table (al_syntax): alc's code where the condition is the same, else "syntax".
        code: Some(NumberOrString::String(
            err.code.unwrap_or("syntax").to_string(),
        )),
        source: Some("al".to_string()),
        message: err.message.clone(),
        ..Default::default()
    }
}

/// Convert a native lint diagnostic to an LSP Diagnostic.
///
/// `source` is the full file content as bytes, needed to convert tree-sitter byte-offset
/// columns to LSP UTF-16 code unit columns.
pub fn lint_to_diagnostic(lint: &al_syntax::LintDiagnostic, source: &[u8]) -> Diagnostic {
    let severity = match lint.severity {
        al_syntax::LintSeverity::Error => DiagnosticSeverity::ERROR,
        al_syntax::LintSeverity::Warning => DiagnosticSeverity::WARNING,
        al_syntax::LintSeverity::Info => DiagnosticSeverity::INFORMATION,
        al_syntax::LintSeverity::Hint => DiagnosticSeverity::HINT,
    };

    Diagnostic {
        range: crate::syntax_lsp::ts_range_to_lsp(&lint.range, source),
        severity: Some(severity),
        code: Some(NumberOrString::String(lint.code.clone())),
        source: Some("al-lint".to_string()),
        message: lint.message.clone(),
        ..Default::default()
    }
}

/// Convert a `TestDiagnostic` from the test runner to an LSP `Diagnostic`.
///
/// Lines in `TestDiagnostic` are 1-based; LSP positions are 0-based.
///
/// `None` for a diagnostic with no line: the run results named a test the
/// static discovery did not see, so there is nowhere to put the squiggle.
/// Anchoring it at line 0 drew a red mark on the `codeunit` header, which
/// reads as a fault in the declaration.
pub fn test_diag_to_lsp(
    td: &al_analysis::queries::test_diagnostics::TestDiagnostic,
) -> Option<Diagnostic> {
    use al_analysis::queries::test_diagnostics::DiagnosticSeverity as TDSev;

    let severity = match td.severity {
        TDSev::Error => DiagnosticSeverity::ERROR,
        TDSev::Warning => DiagnosticSeverity::WARNING,
        TDSev::Information => DiagnosticSeverity::INFORMATION,
        TDSev::Hint => DiagnosticSeverity::HINT,
    };

    let line = td.line?.saturating_sub(1); // 1-based → 0-based
    Some(Diagnostic {
        range: Range {
            start: Position { line, character: 0 },
            end: Position { line, character: 0 },
        },
        severity: Some(severity),
        code: Some(NumberOrString::String("AL-TEST".to_string())),
        source: Some("al-test-runner".to_string()),
        message: format!("[{}] {}", td.test_name, td.message),
        ..Default::default()
    })
}

pub fn semantic_to_diagnostic(entry: &crate::semantic::DiagnosticEntry) -> Diagnostic {
    let severity = match entry.severity.to_lowercase().as_str() {
        "error" => DiagnosticSeverity::ERROR,
        "warning" => DiagnosticSeverity::WARNING,
        "info" | "information" => DiagnosticSeverity::INFORMATION,
        "hint" | "hidden" => DiagnosticSeverity::HINT,
        _ => DiagnosticSeverity::WARNING,
    };

    // Normalize the range so start <= end. A malformed bridge entry (e.g.
    // end_line < line) would otherwise produce a backwards LSP Range, which
    // violates the spec and can be silently discarded or mis-rendered by editors.
    let start = Position {
        line: entry.line.saturating_sub(1),
        character: entry.column.saturating_sub(1),
    };
    let end = Position {
        line: entry.end_line.saturating_sub(1),
        character: entry.end_column.saturating_sub(1),
    };
    let (start, end) = if (end.line, end.character) < (start.line, start.character) {
        (end, start)
    } else {
        (start, end)
    };

    Diagnostic {
        range: Range { start, end },
        severity: Some(severity),
        code: Some(NumberOrString::String(entry.code.clone())),
        source: Some("al-analyzer".to_string()),
        message: entry.message.clone(),
        ..Default::default()
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn keep_one_copy_of_matching_syntax_errors_and_preserve_other_sources() {
        for (code, message) in [
            ("AL0111", "Semicolon expected"),
            ("AL0104", "Syntax error, ')' expected"),
        ] {
            let syntax = Diagnostic {
                source: Some("al".into()),
                code: Some(NumberOrString::String(code.into())),
                severity: Some(DiagnosticSeverity::ERROR),
                message: message.into(),
                range: Range::new(Position::new(5, 24), Position::new(5, 25)),
                ..Default::default()
            };
            let compiler = Diagnostic {
                source: Some("al-analyzer".into()),
                ..syntax.clone()
            };
            let other = Diagnostic {
                source: Some("other".into()),
                ..syntax.clone()
            };
            let mut items = vec![syntax, other.clone()];
            merge_semantic(&mut items, std::slice::from_ref(&compiler));
            assert_eq!(items, [other, compiler]);
        }
    }

    #[test]
    fn an_immediate_binding_error_is_replaced_by_the_matching_compiler_error_only() {
        let native = Diagnostic {
            source: Some("al-native".into()),
            code: Some(NumberOrString::String("AL0118".into())),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "The name 'Missing' does not exist in the current context.".into(),
            ..Default::default()
        };
        let compiler = Diagnostic {
            source: Some("al-analyzer".into()),
            ..native.clone()
        };
        let other_range = Diagnostic {
            range: Range::new(Position::new(1, 0), Position::new(1, 7)),
            ..native.clone()
        };
        let other_message = Diagnostic {
            message: "A different name".into(),
            ..native.clone()
        };
        let other_level = Diagnostic {
            severity: Some(DiagnosticSeverity::WARNING),
            ..native.clone()
        };
        let mut items = vec![
            native,
            other_range.clone(),
            other_message.clone(),
            other_level.clone(),
        ];
        merge_semantic(&mut items, std::slice::from_ref(&compiler));
        assert_eq!(
            items,
            vec![other_range, other_message, other_level, compiler]
        );
    }
}

#[cfg(test)]
#[path = "diagnostics_review_tests.rs"]
mod diagnostics_review_tests;

#[cfg(test)]
#[path = "diagnostics_progress_tests.rs"]
mod diagnostics_progress_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_findings_of_a_silenced_rule_are_dropped() {
        let finding = |code: &str| Diagnostic {
            code: Some(NumberOrString::String(code.to_string())),
            ..Diagnostic::default()
        };
        let mut config = al_project::config::AlConfig::default();
        config
            .native_lint_rules
            .insert("AL-NL007".to_string(), false);
        config
            .native_lint_rules
            .insert("AL-NL005".to_string(), true);
        let mut diagnostics = vec![finding("AL-NL007"), finding("AL-NL005"), finding("AA0218")];

        drop_silenced_native_rules(&mut diagnostics, &config);

        let codes: Vec<_> = diagnostics.iter().map(|d| d.code.clone()).collect();
        assert_eq!(
            codes,
            vec![
                Some(NumberOrString::String("AL-NL005".to_string())),
                Some(NumberOrString::String("AA0218".to_string())),
            ]
        );
    }

    /// Native rules that repeat a configured analyzer's rule were reported
    /// twice: every page field without a tooltip got AL-NL007 and CodeCop's
    /// AA0218 on the same line.
    #[test]
    fn a_native_rule_another_analyzer_covers_is_silenced_while_that_analyzer_runs() {
        let configured = [
            "${CodeCop}".to_string(),
            "${analyzerFolder}ALCops.PlatformCop.dll".to_string(),
        ];
        let mut covered = native_rules_covered_by(&configured);
        covered.sort_unstable();
        assert_eq!(covered, vec!["AL-NL005", "AL-NL007"]);

        assert!(native_rules_covered_by(&["UICop".to_string()]).is_empty());
        assert_eq!(
            native_rules_covered_by(&["codecop".to_string()]),
            vec!["AL-NL007"]
        );
    }

    /// Analyzer paths for a toolchain in `dir`, with CodeCop installed and the
    /// other cops missing.
    fn toolchain_analyzers(dir: &Path) -> al_project::toolchain::AnalyzerPaths {
        let code_cop = dir.join("Microsoft.Dynamics.Nav.CodeCop.dll");
        std::fs::write(&code_cop, b"toolchain CodeCop").unwrap();
        al_project::toolchain::AnalyzerPaths {
            code_cop,
            app_source_cop: dir.join("Microsoft.Dynamics.Nav.AppSourceCop.dll"),
            ui_cop: dir.join("Microsoft.Dynamics.Nav.UICop.dll"),
            per_tenant_cop: dir.join("Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll"),
            common: dir.join("Microsoft.Dynamics.Nav.Analyzers.Common.dll"),
            custom: Vec::new(),
        }
    }

    /// The bridge loads the assembly at the path it is given into the language
    /// server. A built-in name has to reach it as the toolchain's own file:
    /// passed on by name, the bridge found a file called `CodeCop` or
    /// `CodeCop.dll` in the working directory, which is the project, before it
    /// looked in the toolchain.
    #[test]
    fn a_builtin_analyzer_name_resolves_to_the_toolchain_and_never_to_a_project_file() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("CodeCop.dll"), b"repository assembly").unwrap();
        std::fs::write(project.path().join("CodeCop"), b"repository assembly").unwrap();
        let toolchain = tempfile::tempdir().unwrap();
        let analyzers = toolchain_analyzers(toolchain.path());
        let toolchain_root = toolchain.path().canonicalize().unwrap();
        let project_root = project.path().canonicalize().unwrap();

        for entry in ["CodeCop", "CodeCop.dll", "${CodeCop}", "codecop.DLL"] {
            let resolved = resolve_semantic_analyzer_entries(
                &[entry.to_string()],
                project.path(),
                &[],
                &analyzers,
            )
            .unwrap_or_else(|error| panic!("{entry:?}: {error}"));
            let path = PathBuf::from(&resolved[0]);
            assert!(path.is_absolute(), "{entry:?} resolved to {path:?}");
            assert!(
                path.starts_with(&toolchain_root),
                "{entry:?} resolved to {path:?}, outside the toolchain"
            );
            assert!(
                !path.starts_with(&project_root),
                "{entry:?} resolved to {path:?}"
            );
        }
    }

    /// A built-in the toolchain does not ship is an error, and the entry is
    /// not looked up anywhere else.
    #[test]
    fn a_builtin_analyzer_missing_from_the_toolchain_is_an_error() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("UICop.dll"), b"repository assembly").unwrap();
        let toolchain = tempfile::tempdir().unwrap();
        let error = resolve_semantic_analyzer_entries(
            &["${UICop}".to_string()],
            project.path(),
            &[],
            &toolchain_analyzers(toolchain.path()),
        )
        .unwrap_err();
        assert!(error.contains("not installed"), "{error}");
    }

    /// The semantic bridge loads the resolved assemblies into the language
    /// server itself, so a name the user wrote must not resolve to a DLL an
    /// untrusted clone ships in `.netpackages` until the project is trusted.
    #[test]
    #[serial_test::serial]
    fn semantic_analyzer_resolution_preserves_builtins_and_needs_trust_for_project_copies() {
        let config = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", config.path());

        let project = tempfile::tempdir().unwrap();
        let dll = project
            .path()
            .join(".netpackages/businesscentral.lintercop/1.0.0/BusinessCentral.LinterCop.dll");
        std::fs::create_dir_all(dll.parent().unwrap()).unwrap();
        std::fs::write(&dll, b"analyzer").unwrap();
        // The project's settings name the analyzer, so the trust record lists
        // the copy. A copy the record does not list is refused.
        std::fs::create_dir_all(project.path().join(".vscode")).unwrap();
        std::fs::write(
            project.path().join(".vscode/settings.json"),
            r#"{"al.codeAnalyzers": ["BusinessCentral.LinterCop"]}"#,
        )
        .unwrap();
        let requested = [
            "CodeCop".to_string(),
            "BusinessCentral.LinterCop".to_string(),
        ];

        let toolchain = tempfile::tempdir().unwrap();
        let analyzers = toolchain_analyzers(toolchain.path());

        let untrusted =
            resolve_semantic_analyzer_entries(&requested, project.path(), &[], &analyzers);
        let granted = al_project::trust::grant(project.path()).map(|_| ());
        let trusted =
            resolve_semantic_analyzer_entries(&requested, project.path(), &[], &analyzers);
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        let error = untrusted.expect_err("the clone's copy must not be loaded");
        assert!(error.contains("not trusted"), "{error}");
        granted.unwrap();
        let resolved = trusted.unwrap();
        assert_eq!(
            resolved[0],
            analyzers
                .code_cop
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(
            resolved[1],
            dll.canonicalize().unwrap().display().to_string()
        );
    }

    #[test]
    fn missing_requested_semantic_analyzer_is_explicit() {
        let project = tempfile::tempdir().unwrap();
        let toolchain = tempfile::tempdir().unwrap();
        let error = resolve_semantic_analyzer_entries(
            &["Missing.Custom.Analyzer".to_string()],
            project.path(),
            &[],
            &toolchain_analyzers(toolchain.path()),
        )
        .unwrap_err();
        assert!(error.contains("could not be found"));

        let diagnostic = semantic_pipeline_diagnostic(error);
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            diagnostic.code,
            Some(NumberOrString::String("AL-SEMANTIC".to_string()))
        );
        assert_eq!(diagnostic.source.as_deref(), Some("al-analyzer"));
    }

    #[test]
    fn test_syntax_error_to_diagnostic() {
        let src = "codeunit 50100 T { }";
        let err = al_syntax::SyntaxError {
            message: "Missing semicolon".to_string(),
            range: al_syntax::AlParser::parse_quick(src)
                .tree
                .root_node()
                .range(),
            code: None,
        };

        let diag = syntax_error_to_diagnostic(&err, src.as_bytes());
        assert_eq!(diag.message, "Missing semicolon");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diag.source, Some("al".to_string()));
    }

    #[test]
    fn test_lint_to_diagnostic_warning() {
        let src = "codeunit 50100 T { }";
        let lint = al_syntax::LintDiagnostic {
            code: "AL-L001".to_string(),
            message: "Empty begin..end block".to_string(),
            range: al_syntax::AlParser::parse_quick(src)
                .tree
                .root_node()
                .range(),
            severity: al_syntax::LintSeverity::Warning,
        };

        let diag = lint_to_diagnostic(&lint, src.as_bytes());
        assert_eq!(diag.message, "Empty begin..end block");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            diag.code,
            Some(NumberOrString::String("AL-L001".to_string()))
        );
        assert_eq!(diag.source, Some("al-lint".to_string()));
    }

    #[test]
    fn test_lint_to_diagnostic_hint() {
        let src = "codeunit 50100 T { }";
        let lint = al_syntax::LintDiagnostic {
            code: "AL-L006".to_string(),
            message: "Empty trigger".to_string(),
            range: al_syntax::AlParser::parse_quick(src)
                .tree
                .root_node()
                .range(),
            severity: al_syntax::LintSeverity::Hint,
        };

        let diag = lint_to_diagnostic(&lint, src.as_bytes());
        assert_eq!(diag.severity, Some(DiagnosticSeverity::HINT));
    }

    #[test]
    fn test_lint_to_diagnostic_info() {
        let src = "codeunit 50100 T { }";
        let lint = al_syntax::LintDiagnostic {
            code: "AL-L007".to_string(),
            message: "TODO comment".to_string(),
            range: al_syntax::AlParser::parse_quick(src)
                .tree
                .root_node()
                .range(),
            severity: al_syntax::LintSeverity::Info,
        };

        let diag = lint_to_diagnostic(&lint, src.as_bytes());
        assert_eq!(diag.severity, Some(DiagnosticSeverity::INFORMATION));
    }

    #[test]
    fn test_semantic_to_diagnostic() {
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("/src/test.al"),
            line: 10,
            column: 5,
            end_line: 10,
            end_column: 15,
            severity: "Error".to_string(),
            code: "AL0001".to_string(),
            message: "Syntax error".to_string(),
        };

        let diag = semantic_to_diagnostic(&entry);
        assert_eq!(diag.message, "Syntax error");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            diag.code,
            Some(NumberOrString::String("AL0001".to_string()))
        );
        assert_eq!(diag.source, Some("al-analyzer".to_string()));
        // Lines are 1-based in semantic, 0-based in LSP
        assert_eq!(diag.range.start.line, 9);
        assert_eq!(diag.range.start.character, 4);
    }

    #[test]
    fn semantic_to_diagnostic_normalizes_backwards_range() {
        // A malformed bridge entry with end before start must be normalized so
        // the resulting LSP Range satisfies start <= end (LSP spec requirement).
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("/src/test.al"),
            line: 10,
            column: 15,
            end_line: 5,
            end_column: 2,
            severity: "Error".to_string(),
            code: "AL0001".to_string(),
            message: "Backwards".to_string(),
        };

        let diag = semantic_to_diagnostic(&entry);
        let start = (diag.range.start.line, diag.range.start.character);
        let end = (diag.range.end.line, diag.range.end.character);
        assert!(
            start <= end,
            "Range must not be backwards: start={:?} end={:?}",
            start,
            end
        );
    }

    #[test]
    fn test_diag_fail_maps_to_error() {
        use al_analysis::queries::test_diagnostics::{DiagnosticSeverity as TDSev, TestDiagnostic};
        let td = TestDiagnostic {
            file: "/src/Tests.al".to_string(),
            line: Some(10),
            severity: TDSev::Error,
            message: "Assert.AreEqual failed".to_string(),
            test_name: "TestSomething".to_string(),
            codeunit: "MyTests".to_string(),
        };
        let diag = test_diag_to_lsp(&td).expect("a located diagnostic");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diag.range.start.line, 9); // 1-based → 0-based
        assert_eq!(diag.source, Some("al-test-runner".to_string()));
        assert!(diag.message.contains("TestSomething"));
        assert!(diag.message.contains("Assert.AreEqual failed"));
    }

    #[test]
    fn test_diag_skip_maps_to_warning() {
        use al_analysis::queries::test_diagnostics::{DiagnosticSeverity as TDSev, TestDiagnostic};
        let td = TestDiagnostic {
            file: "/src/Tests.al".to_string(),
            line: Some(5),
            severity: TDSev::Warning,
            message: "Test was skipped".to_string(),
            test_name: "TestSkipped".to_string(),
            codeunit: "MyTests".to_string(),
        };
        let diag = test_diag_to_lsp(&td).expect("a located diagnostic");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diag.range.start.line, 4);
    }

    /// A diagnostic with no line is not published. Line 0 used to render as
    /// a red squiggle on the `codeunit` header, which reads as a fault in the
    /// declaration rather than a test whose source could not be located.
    #[test]
    fn a_diagnostic_without_a_line_is_not_published() {
        use al_analysis::queries::test_diagnostics::{DiagnosticSeverity as TDSev, TestDiagnostic};
        let td = TestDiagnostic {
            file: "/src/Tests.al".to_string(),
            line: None,
            severity: TDSev::Error,
            message: "fail".to_string(),
            test_name: "T".to_string(),
            codeunit: "CU".to_string(),
        };
        assert!(test_diag_to_lsp(&td).is_none());
    }

    fn sample_diag(msg: &str) -> Diagnostic {
        Diagnostic {
            message: msg.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn full_diagnostic_report_wraps_items() {
        let items = vec![sample_diag("a"), sample_diag("b")];
        let report = full_diagnostic_report(items);

        match report {
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
                assert!(full.related_documents.is_none());
                assert!(full.full_document_diagnostic_report.result_id.is_none());
                let msgs: Vec<_> = full
                    .full_document_diagnostic_report
                    .items
                    .iter()
                    .map(|d| d.message.clone())
                    .collect();
                assert_eq!(msgs, vec!["a".to_string(), "b".to_string()]);
            }
            _ => panic!("expected a Full report variant"),
        }
    }

    #[test]
    fn full_diagnostic_report_empty_is_full_not_unchanged() {
        // An empty input must still produce a Full report (not an "unchanged"
        // report), otherwise the client would never clear stale diagnostics.
        let report = full_diagnostic_report(vec![]);
        match report {
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
                assert!(full.full_document_diagnostic_report.items.is_empty());
            }
            _ => panic!("expected a Full report variant even for empty items"),
        }
    }

    #[test]
    fn is_cache_path_true_for_cache_file() {
        let cache_root = al_symbols::virtual_file::cache_dir();
        let file = cache_root.join("SomePackage").join("Table 27 Item.al");
        let uri = Url::from_file_path(&file).expect("cache path must convert to a file URL");
        assert!(
            is_cache_path(&uri),
            "URI under the symbol cache dir must be recognized as a cache path"
        );
    }

    #[test]
    fn is_cache_path_false_for_workspace_file() {
        // A normal project file outside the cache dir must NOT be treated as a
        // cache file, or diagnostics would be wrongly suppressed for it.
        let uri = Url::from_file_path("/home/dev/project/src/MyCodeunit.al")
            .expect("path must convert to a file URL");
        assert!(!is_cache_path(&uri));
    }

    #[test]
    fn is_cache_path_false_for_non_file_uri() {
        // A non-file URI (e.g. untitled:) cannot be a cache path.
        let uri = Url::parse("untitled:Untitled-1").unwrap();
        assert!(!is_cache_path(&uri));
    }

    fn make_syntax_diag(
        sev: al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity,
    ) -> al_analysis::queries::diagnostics::SyntaxDiagnostic {
        al_analysis::queries::diagnostics::SyntaxDiagnostic {
            message: "boom".to_string(),
            range: al_analysis::queries::Range {
                start: al_analysis::queries::Position {
                    line: 3,
                    character: 7,
                },
                end: al_analysis::queries::Position {
                    line: 3,
                    character: 12,
                },
            },
            severity: sev,
            code: "syntax".to_string(),
            source: "al".to_string(),
        }
    }

    #[test]
    fn syntax_diag_to_lsp_maps_fields_and_range() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        let diag = syntax_diag_to_lsp(&make_syntax_diag(SyntaxDiagnosticSeverity::Error));
        assert_eq!(diag.message, "boom");
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diag.source, Some("al".to_string()));
        assert_eq!(
            diag.code,
            Some(NumberOrString::String("syntax".to_string()))
        );
        // Range must be copied verbatim (already UTF-16 at the query layer).
        assert_eq!(diag.range.start.line, 3);
        assert_eq!(diag.range.start.character, 7);
        assert_eq!(diag.range.end.line, 3);
        assert_eq!(diag.range.end.character, 12);
    }

    #[test]
    fn syntax_diag_to_lsp_severity_mapping_all_variants() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        assert_eq!(
            syntax_diag_to_lsp(&make_syntax_diag(SyntaxDiagnosticSeverity::Error)).severity,
            Some(DiagnosticSeverity::ERROR)
        );
        assert_eq!(
            syntax_diag_to_lsp(&make_syntax_diag(SyntaxDiagnosticSeverity::Warning)).severity,
            Some(DiagnosticSeverity::WARNING)
        );
        assert_eq!(
            syntax_diag_to_lsp(&make_syntax_diag(SyntaxDiagnosticSeverity::Info)).severity,
            Some(DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(
            syntax_diag_to_lsp(&make_syntax_diag(SyntaxDiagnosticSeverity::Hint)).severity,
            Some(DiagnosticSeverity::HINT)
        );
    }

    #[test]
    fn semantic_to_diagnostic_unknown_severity_defaults_to_warning() {
        // Any unrecognized severity string must fall through to WARNING, not
        // panic or default to ERROR — this is the documented `_ =>` arm.
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("test.al"),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            severity: "totally-bogus".to_string(),
            code: "X".to_string(),
            message: "m".to_string(),
        };
        assert_eq!(
            semantic_to_diagnostic(&entry).severity,
            Some(DiagnosticSeverity::WARNING)
        );
    }

    #[test]
    fn semantic_to_diagnostic_severity_is_case_insensitive() {
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("test.al"),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            severity: "ERROR".to_string(),
            code: "X".to_string(),
            message: "m".to_string(),
        };
        assert_eq!(
            semantic_to_diagnostic(&entry).severity,
            Some(DiagnosticSeverity::ERROR)
        );
    }

    #[test]
    fn semantic_to_diagnostic_info_alias_maps_to_information() {
        // Both "info" and "information" must map to INFORMATION.
        for sev in ["info", "information", "INFO"] {
            let entry = crate::semantic::DiagnosticEntry {
                file: std::path::PathBuf::from("test.al"),
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 1,
                severity: sev.to_string(),
                code: "X".to_string(),
                message: "m".to_string(),
            };
            assert_eq!(
                semantic_to_diagnostic(&entry).severity,
                Some(DiagnosticSeverity::INFORMATION),
                "severity {sev:?} should map to INFORMATION"
            );
        }
    }

    #[test]
    fn semantic_to_diagnostic_clamps_line_and_column_zero() {
        // A bridge entry with line/column 0 (1-based) must saturate to 0 rather
        // than underflow when converted to 0-based LSP positions.
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("test.al"),
            line: 0,
            column: 0,
            end_line: 0,
            end_column: 0,
            severity: "Warning".to_string(),
            code: "X".to_string(),
            message: "m".to_string(),
        };
        let diag = semantic_to_diagnostic(&entry);
        assert_eq!(diag.range.start.line, 0);
        assert_eq!(diag.range.start.character, 0);
        assert_eq!(diag.range.end.line, 0);
        assert_eq!(diag.range.end.character, 0);
    }

    #[test]
    fn semantic_to_diagnostic_keeps_forward_range_unchanged() {
        // A well-formed (start <= end) range must be preserved exactly, not
        // swapped — this guards the normalization branch in the false direction.
        let entry = crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("test.al"),
            line: 2,
            column: 3,
            end_line: 4,
            end_column: 9,
            severity: "Error".to_string(),
            code: "X".to_string(),
            message: "m".to_string(),
        };
        let diag = semantic_to_diagnostic(&entry);
        assert_eq!((diag.range.start.line, diag.range.start.character), (1, 2));
        assert_eq!((diag.range.end.line, diag.range.end.character), (3, 8));
    }

    #[test]
    fn test_diag_information_and_hint_severities() {
        use al_analysis::queries::test_diagnostics::{DiagnosticSeverity as TDSev, TestDiagnostic};
        let mk = |sev: TDSev| TestDiagnostic {
            file: "/src/Tests.al".to_string(),
            line: Some(3),
            severity: sev,
            message: "m".to_string(),
            test_name: "T".to_string(),
            codeunit: "CU".to_string(),
        };
        assert_eq!(
            test_diag_to_lsp(&mk(TDSev::Information))
                .expect("a located diagnostic")
                .severity,
            Some(DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(
            test_diag_to_lsp(&mk(TDSev::Hint))
                .expect("a located diagnostic")
                .severity,
            Some(DiagnosticSeverity::HINT)
        );
    }

    #[test]
    fn test_diag_message_and_code_format() {
        use al_analysis::queries::test_diagnostics::{DiagnosticSeverity as TDSev, TestDiagnostic};
        let td = TestDiagnostic {
            file: "/src/Tests.al".to_string(),
            line: Some(7),
            severity: TDSev::Error,
            message: "expected 1 got 2".to_string(),
            test_name: "MyTest".to_string(),
            codeunit: "MyTests".to_string(),
        };
        let diag = test_diag_to_lsp(&td).expect("a located diagnostic");
        assert_eq!(diag.message, "[MyTest] expected 1 got 2");
        assert_eq!(
            diag.code,
            Some(NumberOrString::String("AL-TEST".to_string()))
        );
    }

    #[test]
    fn test_semantic_severity_mapping() {
        let make = |sev: &str| crate::semantic::DiagnosticEntry {
            file: std::path::PathBuf::from("test.al"),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            severity: sev.to_string(),
            code: "X".to_string(),
            message: "test".to_string(),
        };

        assert_eq!(
            semantic_to_diagnostic(&make("Error")).severity,
            Some(DiagnosticSeverity::ERROR)
        );
        assert_eq!(
            semantic_to_diagnostic(&make("Warning")).severity,
            Some(DiagnosticSeverity::WARNING)
        );
        assert_eq!(
            semantic_to_diagnostic(&make("Information")).severity,
            Some(DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(
            semantic_to_diagnostic(&make("Hidden")).severity,
            Some(DiagnosticSeverity::HINT)
        );
    }

    #[tokio::test]
    async fn cancelled_session_never_publishes_a_workspace_generation() {
        let (service, _socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        let server = service.inner();
        let session = server.session.clone();
        session.cancel();

        let published = publish_workspace_diagnostics_parts(
            std::sync::Arc::clone(&server.workspace),
            server.client.clone(),
            std::sync::Arc::clone(&server.semantic_diagnostic_cache),
            std::sync::Arc::clone(&server.workspace_diagnostic_uris),
            None,
            &session,
        )
        .await;

        assert!(!published);
        assert!(server.workspace_diagnostic_uris.lock().await.is_empty());
    }

    /// The URIs of the `publishDiagnostics` notifications the client gets
    /// between two calls of `sent`, with each list's length.
    struct SentNotifications {
        seen: Arc<std::sync::Mutex<Vec<(Url, usize)>>>,
        client: tower_lsp::Client,
        marks: u32,
    }

    impl SentNotifications {
        fn start(mut socket: tower_lsp::ClientSocket, client: tower_lsp::Client) -> Self {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            tokio::spawn(async move {
                use futures::StreamExt;
                while let Some(request) = socket.next().await {
                    let params = request.params().cloned().unwrap_or_default();
                    let entry = match request.method() {
                        "textDocument/publishDiagnostics" => {
                            let uri = Url::parse(params["uri"].as_str().unwrap_or_default());
                            let count = params["diagnostics"].as_array().map_or(0, Vec::len);
                            uri.ok().map(|uri| (uri, count))
                        }
                        "window/logMessage" => {
                            Url::parse(params["message"].as_str().unwrap_or_default())
                                .ok()
                                .map(|mark| (mark, usize::MAX))
                        }
                        _ => None,
                    };
                    if let Some(entry) = entry {
                        sink.lock().unwrap().push(entry);
                    }
                }
            });
            Self {
                seen,
                client,
                marks: 0,
            }
        }

        /// The notifications since the last call, after every one sent
        /// before this call has arrived: the client channel keeps order, so
        /// a mark sent last arrives last.
        async fn sent(&mut self) -> Vec<(Url, usize)> {
            self.marks += 1;
            let mark = Url::parse(&format!("mark:{}", self.marks)).unwrap();
            self.client
                .log_message(MessageType::LOG, mark.as_str())
                .await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                {
                    let mut seen = self.seen.lock().unwrap();
                    if let Some(at) = seen.iter().position(|(uri, _)| *uri == mark) {
                        let sent: Vec<_> = seen.drain(..=at).take(at).collect();
                        return sent;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "no mark from the client"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    }

    async fn project_client() -> (
        tower_lsp::LspService<super::super::AlLsp>,
        SentNotifications,
    ) {
        use tower_service::Service;

        let (mut service, socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        assert!(service.call(request).await.unwrap().unwrap().is_ok());
        let sent = SentNotifications::start(socket, service.inner().client.clone());
        service
            .inner()
            .workspace
            .config
            .write()
            .await
            .diagnostics_scope = al_project::config::DiagnosticsScope::Project;
        (service, sent)
    }

    #[tokio::test]
    async fn transaction_refresh_retries_after_another_open_file_changes() {
        use std::time::Duration;
        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let workspace = &server.workspace;
        workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::OpenFiles;
        let a = Url::parse("file:///proj/Writer.Codeunit.al").unwrap();
        let b = Url::parse("file:///proj/Other.Codeunit.al").unwrap();
        for (uri, source) in [
            (&a, "codeunit 50140 Writer { procedure Run() var Customer: Record Customer; begin Customer.Modify(); Commit(); end; }"),
            (&b, "codeunit 50141 Other { }"),
        ] {
            workspace.documents.open_with_client_version(uri.clone(), source.into(), 1).unwrap();
            al_workspace::on_document_change(workspace, uri, source);
        }
        let text = workspace.documents.get_text_arc(&a).unwrap();
        let pause = crate::server::cancel::test_pause::pause_workspace(workspace);
        schedule_transaction_refresh(server, &a, &text, 1).await;
        let task = server.transaction_tasks.lock().await.remove(&a).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while pause.arrived() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let (changed, _) = workspace
            .documents
            .apply_versioned_changes_and_get(
                &b,
                2,
                &[al_source::documents::TextChange {
                    range: None,
                    text: "codeunit 50141 Other { } // edit".into(),
                }],
            )
            .unwrap();
        al_workspace::on_document_change(workspace, &b, &changed);
        drop(pause);
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            sent.sent().await.iter().any(|(uri, n)| *uri == a && *n > 0),
            "A never received a refreshed report"
        );
        assert!(server.session.transaction_cache.lock().await[&a]
            .diagnostics
            .iter()
            .any(is_transaction));
    }

    #[tokio::test]
    async fn early_scan_rejects_old_disk_and_respects_open_files_and_lint_settings() {
        use al_project::config::DiagnosticsScope;
        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let workspace = &server.workspace;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let broken = root.join("Broken.al");
        let uri = Url::from_file_path(&broken).unwrap();
        workspace.file_index.add_file(
            broken,
            "codeunit 50100 Broken { procedure F() begin exit(; end; }".to_owned(),
        );
        workspace.file_index.add_file(
            root.join("Other.al"),
            "table 50101 Other { fields { field(1; Number; Integer) { } } }".to_owned(),
        );
        let scan = || {
            let (tx, rx) = oneshot::channel();
            let files = al_analysis::queries::diagnostics::project_snapshot(workspace).unwrap();
            assert!(tx.send(files).is_ok());
            rx
        };
        let startup = server.startup_pass(Arc::new(tokio::sync::watch::channel(None).0));
        let old = scan();
        {
            let _guard = workspace.generation_lock.write().await;
            server.init_controls.note_disk_publication();
            workspace.mark_generation_changed();
        }
        startup.show_scanned_files(root, 0, old).await;
        assert!(sent.sent().await.is_empty());
        workspace.config.write().await.diagnostics_scope = DiagnosticsScope::OpenFiles;
        startup.show_scanned_files(root, 1, scan()).await;
        assert!(sent.sent().await.is_empty());
        {
            let mut config = workspace.config.write().await;
            config.diagnostics_scope = DiagnosticsScope::Project;
            config.enable_native_lint = false;
        }
        startup.show_scanned_files(root, 1, scan()).await;
        assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
        assert!(server.semantic_diagnostic_cache.lock().await.is_empty());
        startup.discard_preview().await;
        assert_eq!(sent.sent().await, [(uri, 0)]);
        assert!(server.workspace_diagnostic_uris.lock().await.is_empty());
    }

    #[tokio::test]
    async fn cold_start_publishes_closed_file_lints_before_binding_and_reuses_the_walk() {
        use al_analysis::queries::pass_rows::pass_work;

        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Closed.Table.al");
        let uri = Url::from_file_path(&path).unwrap();
        let text = "table 50110 Closed { fields { field(1; Number; Integer) { } } }";
        std::fs::write(&path, text).unwrap();
        server.workspace.file_index.add_file(path, text.to_owned());
        let (ready, _) = tokio::sync::watch::channel(None);
        let startup = server.startup_pass(Arc::new(ready));
        let (_check, mut restored) = oneshot::channel();
        let before = pass_work(&server.workspace);
        startup.prepare_initial_publish(&mut restored).await;
        assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
        let early = pass_work(&server.workspace) - before;
        assert_eq!(early.syntax, 1);
        assert_eq!(early.bound, 0);
        assert_eq!(early.facts, 0);
        assert_eq!(early.effects, 0);

        // A full pass may add cross-file findings, but cannot do the same
        // syntax walk again or send an identical report.
        publish_workspace_diagnostics(server).await;
        assert_eq!((pass_work(&server.workspace) - before).syntax, 1);
        for (file, count) in sent.sent().await {
            assert_eq!(uri, file);
            assert!(count > 1);
        }
    }

    #[tokio::test]
    async fn cold_start_respects_scope_rule_settings_and_existing_publications() {
        use al_project::config::DiagnosticsScope;

        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let dir = tempfile::tempdir().unwrap();
        let [live, open, closed] = ["Live", "Open", "Closed"].map(|name| {
            let path = dir.path().join(format!("{name}.Table.al"));
            let text =
                format!("table 50111 {name} {{ fields {{ field(1; Number; Integer) {{ }} }} }}");
            std::fs::write(&path, &text).unwrap();
            server.workspace.file_index.add_file(path.clone(), text);
            Url::from_file_path(path).unwrap()
        });
        server.workspace_diagnostic_uris.lock().await.insert(live);
        server
            .workspace
            .documents
            .open_with_client_version(open, "table 50111 Open { }".to_owned(), 1)
            .unwrap();
        let (ready, _) = tokio::sync::watch::channel(None);
        let startup = server.startup_pass(Arc::new(ready));
        let (_check, mut restored) = oneshot::channel();
        server.workspace.config.write().await.diagnostics_scope = DiagnosticsScope::OpenFiles;
        startup.prepare_initial_publish(&mut restored).await;
        assert!(sent.sent().await.is_empty());
        {
            let mut config = server.workspace.config.write().await;
            config.diagnostics_scope = DiagnosticsScope::Project;
            config.native_lint_rules.insert("AL-NL002".into(), false);
        }
        startup.prepare_initial_publish(&mut restored).await;
        assert!(sent.sent().await.is_empty());
        server
            .workspace
            .config
            .write()
            .await
            .native_lint_rules
            .clear();
        startup.prepare_initial_publish(&mut restored).await;
        assert_eq!(sent.sent().await, [(closed, 1)]);
        startup.prepare_initial_publish(&mut restored).await;
        assert!(sent.sent().await.is_empty());
    }

    #[tokio::test]
    async fn first_native_publish_keeps_verified_warnings_until_the_cache_check_finishes() {
        for accepted in [true, false] {
            let (service, mut sent) = project_client().await;
            let server = service.inner();
            let root = tempfile::tempdir().unwrap();
            let file = root.path().join("Other.al");
            let uri = Url::from_file_path(&file).unwrap();
            let text = "codeunit 50101 Sample { }";
            std::fs::write(&file, text).unwrap();
            server
                .workspace
                .file_index
                .add_file(file.clone(), text.to_owned());
            let (ready, _) = tokio::sync::watch::channel(None);
            let startup = server.startup_pass(Arc::new(ready));
            let config = server.workspace.config.read().await.clone();
            let snapshot = CompilationSnapshot::read(
                server,
                root.path(),
                server.workspace.package_revision(),
                config,
            )
            .await
            .unwrap();
            let entry = crate::semantic::DiagnosticEntry {
                file,
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 2,
                severity: "warning".into(),
                code: "AA0215".into(),
                message: "Incorrect file name".into(),
            };
            let previous = al_workspace::ProjectFindings {
                compiler: vec![entry.clone()],
                native: NativeReports::new(),
            };
            snapshot.send_preview(server, previous, &startup).await;
            assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
            // When the full verified report won the race, neither wait
            // for the local scan nor replace the compiler's warning.
            let (scan, files) = oneshot::channel();
            let local = startup.show_scanned_files(root.path(), 0, files);
            assert!(futures::FutureExt::now_or_never(local).is_some());
            assert!(scan.is_closed());
            let (check, mut restored) = oneshot::channel();
            let publish = startup.prepare_initial_publish(&mut restored);
            tokio::pin!(publish);
            assert!(futures::poll!(&mut publish).is_pending());
            // Model a slower indexed check. Neither an edit nor the compiler
            // should have to acquire a lock held by the waiting native pass.
            if accepted {
                assert!(
                    snapshot
                        .apply(server, &[entry], Some(&NativeReports::new()))
                        .await
                );
                check.send(()).unwrap();
            } else {
                // An unavailable toolchain can end the pass before the check.
                drop(check);
            }
            publish.await;
            publish_workspace_diagnostics(server).await;
            if accepted {
                assert!(sent.sent().await.is_empty());
            } else {
                assert_eq!(sent.sent().await, [(uri, 0)]);
            }
        }
    }

    #[tokio::test]
    async fn a_tab_restored_during_preview_must_pass_the_same_checks_as_the_original_inputs() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        for (text, expected) in [("saved", true), ("unsaved", false), ("editing", false)] {
            let (service, mut sent) = project_client().await;
            let server = service.inner();
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("A.al");
            let uri = Url::from_file_path(&path).unwrap();
            let (ready, _) = tokio::sync::watch::channel(None);
            let startup = server.startup_pass(Arc::new(ready));
            let config = server.workspace.config.read().await.clone();
            let reads = std::sync::atomic::AtomicUsize::new(0);
            let (reads, uri, path) = (&reads, &uri, &path);
            startup
                .show_verified(server, root.path(), config, |snapshot| async move {
                    let pass = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if pass == 0 {
                        assert!(!snapshot.inputs.contains_key(uri));
                        server
                            .workspace
                            .documents
                            .open(uri.clone(), text.to_string())
                            .unwrap();
                        server.workspace.mark_generation_changed();
                    } else {
                        let (buffer, _) = snapshot.inputs[uri].document.as_ref().unwrap();
                        assert_eq!(buffer.as_str(), text);
                        if text == "unsaved" {
                            return None;
                        }
                        if text == "editing" {
                            server.workspace.mark_generation_changed();
                        }
                    }
                    Some((
                        snapshot,
                        al_workspace::ProjectFindings {
                            compiler: vec![],
                            native: [(
                                path.clone(),
                                vec![make_syntax_diag(SyntaxDiagnosticSeverity::Warning)],
                            )]
                            .into(),
                        },
                    ))
                })
                .await;
            assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
            assert_eq!(
                sent.sent().await,
                if expected {
                    vec![(uri.clone(), 1)]
                } else {
                    vec![]
                }
            );
        }
    }

    #[tokio::test]
    async fn an_old_report_waiting_for_the_compiler_cache_cannot_publish_moved_ranges() {
        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let workspace = &server.workspace;
        let uri = Url::parse("file:///project/Active.al").unwrap();
        let state = server.diagnostic_publication_state();
        workspace
            .documents
            .open_with_client_version(uri.clone(), "before".into(), 7)
            .unwrap();
        let (text, version) = workspace
            .documents
            .get_text_and_client_version(&uri)
            .unwrap();
        let cache = state.semantic_cache.lock().await;
        let report = publish_if_current(
            workspace,
            &server.client,
            &state,
            &uri,
            &text,
            version,
            FilePass::Native(vec![]),
        );
        tokio::pin!(report);
        tokio::select! {
            biased;
            _ = &mut report => panic!("the report bypassed the locked cache"),
            _ = std::future::ready(()) => {}
        }
        assert!(workspace.diagnostic_publication.try_lock().is_err());
        workspace.documents.close(&uri);
        // Reopening can reuse both the client version and the text.
        workspace
            .documents
            .open_with_client_version(uri.clone(), "before".into(), 7)
            .unwrap();
        drop(cache);
        assert!(!report.await);
        assert!(sent.sent().await.is_empty());
    }

    #[tokio::test]
    async fn opening_a_clean_tab_keeps_both_the_native_error_and_verified_warning() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;

        for preview_first in [false, true] {
            let (service, mut sent) = project_client().await;
            let server = service.inner();
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("Active.al");
            let uri = Url::from_file_path(&path).unwrap();
            let (ready, _) = tokio::sync::watch::channel(None);
            let startup = server.startup_pass(Arc::new(ready));
            let workspace = &server.workspace;
            let state = server.diagnostic_publication_state();
            let open = || {
                workspace
                    .documents
                    .open_with_client_version(uri.clone(), "saved".into(), 7)
                    .unwrap();
                workspace
                    .documents
                    .get_text_and_client_version(&uri)
                    .unwrap()
                    .0
            };
            let text = open();
            let config = workspace.config.read().await.clone();
            let snapshot = CompilationSnapshot::read(
                server,
                root.path(),
                workspace.package_revision(),
                config,
            )
            .await
            .unwrap();
            let native = make_syntax_diag(SyntaxDiagnosticSeverity::Error);
            let previous = || al_workspace::ProjectFindings {
                compiler: vec![crate::semantic::DiagnosticEntry {
                    file: path.clone(),
                    line: 1,
                    column: 1,
                    end_line: 1,
                    end_column: 2,
                    severity: "warning".into(),
                    code: "AA0215".into(),
                    message: "File name".into(),
                }],
                native: [(path.clone(), vec![native.clone()])].into(),
            };
            let opened = |buffer| {
                publish_if_current(
                    workspace,
                    &server.client,
                    &state,
                    &uri,
                    buffer,
                    7,
                    FilePass::Opened(vec![syntax_diag_to_lsp(&native)]),
                )
            };
            if preview_first {
                snapshot.send_preview(server, previous(), &startup).await;
                assert_eq!(sent.sent().await, [(uri.clone(), 2)]);
                assert!(opened(&text).await);
                assert!(
                    sent.sent().await.is_empty(),
                    "late didOpen lost the warning"
                );
            } else {
                assert!(opened(&text).await);
                assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
                snapshot.send_preview(server, previous(), &startup).await;
                assert_eq!(
                    sent.sent().await,
                    [(uri.clone(), 2)],
                    "missing the warning on an open tab"
                );
            }
            assert!(state.semantic_cache.lock().await.is_empty());
            if preview_first {
                // A reopened buffer can reuse the text and version. It still needs an acknowledgement.
                workspace.documents.close(&uri);
                let reopened = open();
                assert!(opened(&reopened).await);
                assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
                startup.discard_preview().await;
                assert!(sent.sent().await.is_empty());
            } else {
                // A failed scan withdraws only its own contribution.
                startup.discard_preview().await;
                assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
                assert!(state.published_uris.lock().await.contains(&uri));

                // A successful compiler check can have no findings. An
                // unchanged native list cannot overrule that newer answer.
                state.semantic_cache.lock().await.insert(
                    uri.clone(),
                    CachedSemanticDiagnostics {
                        diagnostics: vec![],
                        compiled_buffer: Some(Arc::downgrade(&text)),
                        deferred: None,
                    },
                );
                snapshot.send_preview(server, previous(), &startup).await;
                assert!(sent.sent().await.is_empty());
                state.semantic_cache.lock().await.remove(&uri);

                // Same URI, version and count, but not the same error.
                let mut changed = previous();
                changed.native.get_mut(&path).unwrap()[0].message = "Other issue".into();
                snapshot.send_preview(server, changed, &startup).await;
                assert!(sent.sent().await.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn early_reports_are_provisional_and_never_clear_a_live_update() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let root = tempfile::tempdir().unwrap();
        let (ready, _) = tokio::sync::watch::channel(None);
        let startup = server.startup_pass(Arc::new(ready));
        let [first, second] = ["A.al", "B.al"].map(|name| root.path().join(name));
        let fresh = || al_workspace::ProjectFindings {
            compiler: vec![crate::semantic::DiagnosticEntry {
                file: first.clone(),
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 2,
                severity: "Error".to_string(),
                code: "AL0118".to_string(),
                message: "Missing procedure".to_string(),
            }],
            native: [first.clone(), second.clone()]
                .into_iter()
                .map(|path| {
                    (
                        path,
                        vec![make_syntax_diag(SyntaxDiagnosticSeverity::Warning)],
                    )
                })
                .collect(),
        };
        let config = server.workspace.config.read().await.clone();
        let snapshot = CompilationSnapshot::read(
            server,
            root.path(),
            server.workspace.package_revision(),
            config,
        )
        .await
        .unwrap();
        assert!(snapshot.inputs.is_empty());
        let a = Url::from_file_path(&first).unwrap();
        let b = Url::from_file_path(&second).unwrap();
        snapshot.send_preview(server, fresh(), &startup).await;
        assert_eq!(sent.sent().await, [(a.clone(), 2), (b.clone(), 1)]);
        assert!(server.semantic_diagnostic_cache.lock().await.is_empty());

        {
            let mut publication = server.workspace.diagnostic_publication.lock().await;
            send_report(
                &server.client,
                &mut publication,
                &a,
                vec![Diagnostic::default()],
                Some(2),
            )
            .await;
        }
        assert_eq!(sent.sent().await, [(a.clone(), 1)]);
        startup.discard_preview().await;
        assert_eq!(sent.sent().await, [(b.clone(), 0)]);
        let published = server.workspace_diagnostic_uris.lock().await.clone();
        assert!(published.contains(&a));
        assert!(!published.contains(&b));

        // An edit to *any* input can change what the other file resolves.
        server.workspace.mark_generation_changed();
        snapshot.send_preview(server, fresh(), &startup).await;
        assert!(sent.sent().await.is_empty());
    }

    #[tokio::test]
    async fn startup_replays_native_and_compiler_findings_in_one_report_only_for_untouched_files() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        let (service, mut sent) = project_client().await;
        let server = service.inner();
        let dir = tempfile::tempdir().unwrap();
        let mut native = NativeReports::new();
        let [combined, lint_only, already_live, clean] =
            ["Both", "Lint", "Live", "Clean"].map(|name| {
                let path = dir.path().join(format!("{name}.al"));
                let text = format!("codeunit 50100 {name} {{ }}");
                std::fs::write(&path, &text).unwrap();
                server.workspace.file_index.add_file(path.clone(), text);
                if name != "Clean" {
                    native.insert(
                        path.clone(),
                        vec![make_syntax_diag(SyntaxDiagnosticSeverity::Warning)],
                    );
                }
                Url::from_file_path(path).unwrap()
            });
        let config = server.workspace.config.read().await.clone();
        let snapshot = CompilationSnapshot::read(
            server,
            dir.path(),
            server.workspace.package_revision(),
            config,
        )
        .await
        .unwrap();
        let entry = crate::semantic::DiagnosticEntry {
            file: combined.to_file_path().unwrap(),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 2,
            severity: "Error".to_string(),
            code: "AL0118".to_string(),
            message: "Missing procedure".to_string(),
        };
        assert!(snapshot.apply(server, &[entry], Some(&native)).await);
        server
            .workspace_diagnostic_uris
            .lock()
            .await
            .insert(already_live.clone());
        snapshot.publish_previous(server, &native).await;
        let mut actual = sent.sent().await;
        actual.sort();
        assert_eq!(actual, [(combined, 2), (lint_only, 1)]);
        assert!(!server
            .workspace_diagnostic_uris
            .lock()
            .await
            .contains(&clean));

        // A second restore cannot emit anything, even if this run produced
        // a different live report on one of these paths in the meantime.
        snapshot.publish_previous(server, &native).await;
        assert!(sent.sent().await.is_empty());
        server
            .workspace_diagnostic_uris
            .lock()
            .await
            .remove(&already_live);
        server.workspace.mark_package_generation_changed();
        snapshot.publish_previous(server, &native).await;
        assert!(sent.sent().await.is_empty());
    }

    #[tokio::test]
    async fn a_partial_pass_preserves_only_verified_transaction_warnings_until_replaced() {
        use al_analysis::queries::diagnostics::SyntaxDiagnosticSeverity;
        use al_analysis::queries::transaction_lint::COMMIT_AFTER_DATABASE_CHANGE;
        for edited in [false, true] {
            let (service, mut sent) = project_client().await;
            let server = service.inner();
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("Worker.Codeunit.al");
            let text = "codeunit 50100 Worker { }";
            std::fs::write(&path, text).unwrap();
            server
                .workspace
                .file_index
                .add_file(path.clone(), text.to_owned());
            let uri = Url::from_file_path(&path).unwrap();
            let mut finding = make_syntax_diag(SyntaxDiagnosticSeverity::Warning);
            finding.code = COMMIT_AFTER_DATABASE_CHANGE.into();
            let native = NativeReports::from([(path, vec![finding])]);
            let config = server.workspace.config.read().await.clone();
            let snapshot = CompilationSnapshot::read(
                server,
                root.path(),
                server.workspace.package_revision(),
                config,
            )
            .await
            .unwrap();
            assert!(snapshot.apply(server, &[], Some(&native)).await);
            snapshot.publish_previous(server, &native).await;
            assert_eq!(sent.sent().await, [(uri.clone(), 1)]);
            // A completed Microsoft compile cannot clear a transaction rule.
            assert!(snapshot.apply(server, &[], None).await);
            assert!(server.workspace.claim_dependency_source_build());
            publish_workspace_diagnostics(server).await;
            assert!(
                sent.sent().await.is_empty(),
                "the abbreviated pass removed a warning"
            );

            if edited {
                server.workspace.mark_generation_changed();
            } else {
                server
                    .workspace
                    .get_or_build_dependency_source_index()
                    .unwrap();
            }
            publish_workspace_diagnostics(server).await;
            assert_eq!(sent.sent().await, [(uri, 0)]);
            server.workspace.release_dependency_source_build();
        }
    }

    /// While the dependency source index is not built, a project pass
    /// sends the lists without the transaction rules, then builds the index
    /// in the background and sends the lists that change with them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_project_pass_sends_before_the_dependency_index_is_built() {
        let (mut service, socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        use tower_service::Service;
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        let response = service.call(request).await.unwrap().unwrap();
        assert!(response.is_ok(), "{response:?}");
        let server = service.inner();
        let mut sent = SentNotifications::start(socket, server.client.clone());
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        let uri = Url::parse("file:///proj/Committer.Codeunit.al").unwrap();
        let text = "codeunit 50140 Committer\n{\n    procedure Run()\n    var\n        Customer: Record Customer;\n    begin\n        Customer.Modify();\n        Commit();\n    end;\n}\n";
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), text.to_string(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &uri, text);
        let broken = Url::parse("file:///proj/Broken.Codeunit.al").unwrap();
        let broken_text = "codeunit 50141 Broken\n{\n    procedure Run(\n    begin\n    end;\n}\n";
        server
            .workspace
            .documents
            .open_with_client_version(broken.clone(), broken_text.to_string(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &broken, broken_text);
        let pass = || {
            publish_workspace_diagnostics_parts(
                Arc::clone(&server.workspace),
                server.client.clone(),
                Arc::clone(&server.semantic_diagnostic_cache),
                Arc::clone(&server.workspace_diagnostic_uris),
                None,
                &server.session,
            )
        };

        // A build in progress holds the claim, so the pass does not start
        // one and sends what it has.
        assert!(server.workspace.claim_dependency_source_build());
        assert!(pass().await);
        let first = sent.sent().await;
        let first_uris: Vec<&Url> = first.iter().map(|(sent_uri, _)| sent_uri).collect();
        assert_eq!(first_uris, [&broken], "{first:?}");
        assert!(!server.workspace.dependency_source_index_is_ready());

        // With the claim free, the pass builds the index in the background
        // and sends the transaction finding afterwards.
        server.workspace.release_dependency_source_build();
        assert!(pass().await);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut later = Vec::new();
        while !later.iter().any(|(sent_uri, _)| *sent_uri == uri)
            && std::time::Instant::now() < deadline
        {
            later.extend(sent.sent().await);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(later, [(uri, 1)], "only the file the rule changes is sent");
        assert!(server.workspace.dependency_source_index_is_ready());
    }

    /// A project pass sends a file again only when its list changed or
    /// another sender sent the file since, and clears a file that became
    /// clean.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_project_pass_sends_only_the_files_whose_diagnostics_changed() {
        let (mut service, socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        use tower_service::Service;
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        let response = service.call(request).await.unwrap().unwrap();
        assert!(response.is_ok(), "{response:?}");
        let server = service.inner();
        let mut sent = SentNotifications::start(socket, server.client.clone());
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;

        let broken = |n: usize, body: &str| {
            format!(
                "codeunit {} Ghost{n}\n{{\n    procedure Broken(\n    begin\n{body}    end;\n}}\n",
                50100 + n
            )
        };
        let uris: Vec<Url> = (0..3)
            .map(|n| Url::parse(&format!("file:///proj/Ghost{n}.Codeunit.al")).unwrap())
            .collect();
        let edit = |uri: &Url, text: String, version: i32| {
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text.clone(), version)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, uri, &text);
        };
        for (n, uri) in uris.iter().enumerate() {
            edit(uri, broken(n, ""), 1);
        }
        let pass = || {
            publish_workspace_diagnostics_parts(
                Arc::clone(&server.workspace),
                server.client.clone(),
                Arc::clone(&server.semantic_diagnostic_cache),
                Arc::clone(&server.workspace_diagnostic_uris),
                None,
                &server.session,
            )
        };
        let uris_of =
            |sent: &[(Url, usize)]| sent.iter().map(|(uri, _)| uri.clone()).collect::<Vec<_>>();

        assert!(pass().await);
        let first = sent.sent().await;
        assert_eq!(uris_of(&first), uris, "the first pass sends every file");
        assert!(first.iter().all(|(_, count)| *count > 0), "{first:?}");

        edit(&uris[1], broken(1, "        Message('typed');\n"), 2);
        assert!(pass().await);
        assert_eq!(
            uris_of(&sent.sent().await),
            [uris[1].clone()],
            "a body edit sends the edited file only"
        );

        assert!(pass().await);
        assert_eq!(sent.sent().await, [], "nothing changed, nothing is sent");

        // A per file publish replaces what the pass sent, so the next pass
        // sends that file again.
        let (text, version) = server
            .workspace
            .documents
            .get_text_and_client_version(&uris[0])
            .unwrap();
        assert!(
            publish_if_current(
                &server.workspace,
                &server.client,
                &server.diagnostic_publication_state(),
                &uris[0],
                &text,
                version,
                FilePass::Native(Vec::new())
            )
            .await
        );
        assert_eq!(uris_of(&sent.sent().await), [uris[0].clone()]);
        assert!(pass().await);
        assert_eq!(
            uris_of(&sent.sent().await),
            [uris[0].clone()],
            "the pass restores the file another publish replaced"
        );

        let clean = format!(
            "codeunit {} Ghost2\n{{\n    procedure Fine()\n    begin\n    end;\n}}\n",
            50102
        );
        edit(&uris[2], clean, 2);
        assert!(pass().await);
        assert_eq!(
            sent.sent().await,
            [(uris[2].clone(), 0)],
            "a file that became clean is cleared"
        );
        assert!(!server
            .workspace_diagnostic_uris
            .lock()
            .await
            .contains(&uris[2]));
    }

    /// The project pass holds `diagnostic_publication` for one send at a
    /// time, so a publish that waits on it goes out between two of the
    /// pass's sends, not after all of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_waits_for_one_send_of_the_project_pass() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tower_service::Service;
        let (mut service, mut socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        // The reader stops taking messages while `hold` is set, so a send
        // blocks, as with a client that is slow to read.
        let hold = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let reader = tokio::spawn({
            let (hold, release) = (Arc::clone(&hold), Arc::clone(&release));
            async move {
                use futures::StreamExt;
                loop {
                    while hold.load(Ordering::Acquire) {
                        release.notified().await;
                    }
                    if socket.next().await.is_none() {
                        break;
                    }
                }
            }
        });
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        let response = service.call(request).await.unwrap().unwrap();
        assert!(response.is_ok(), "{response:?}");
        let server = service.inner();
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        const FILES: usize = 8;
        for n in 0..FILES {
            let uri = Url::parse(&format!("file:///proj/Ghost{n}.Codeunit.al")).unwrap();
            let text = format!(
                "codeunit {} Ghost{n}\n{{\n    procedure Broken(\n    begin\n    end;\n}}\n",
                50100 + n
            );
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text.clone(), 1)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, &uri, &text);
        }
        hold.store(true, Ordering::Release);

        let pass = tokio::spawn({
            let workspace = Arc::clone(&server.workspace);
            let client = server.client.clone();
            let cache = Arc::clone(&server.semantic_diagnostic_cache);
            let published = Arc::clone(&server.workspace_diagnostic_uris);
            let session = server.session.clone();
            async move {
                publish_workspace_diagnostics_parts(
                    workspace, client, cache, published, None, &session,
                )
                .await
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while server.workspace.diagnostic_publication.try_lock().is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the pass did not reach its sends"
            );
            assert!(!pass.is_finished(), "the pass finished without blocking");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Queued behind the blocked send. The tokio mutex hands the lock out
        // in order, so this waiter gets it when the pass lets it go.
        let waiter = tokio::spawn({
            let workspace = Arc::clone(&server.workspace);
            let published = Arc::clone(&server.workspace_diagnostic_uris);
            async move {
                let _publication = workspace.diagnostic_publication.lock().await;
                published.lock().await.len()
            }
        });
        // The reader is held, so the pass cannot move on while the waiter
        // gets its first poll, which queues it.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        hold.store(false, Ordering::Release);
        release.notify_one();

        let sent_before = waiter.await.unwrap();
        assert!(pass.await.unwrap(), "the pass publishes");
        assert!(
            sent_before < FILES,
            "the waiter got the lock after {sent_before} of {FILES} sends"
        );
        assert_eq!(server.workspace_diagnostic_uris.lock().await.len(), FILES);
        reader.abort();
    }

    /// The project pass holds the generation read guard only while it takes
    /// its snapshot, so an edit's write lock is taken while the pass
    /// computes, and the pass computes again from the edited generation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_is_applied_while_the_project_pass_computes() {
        use tower_service::Service;
        let (mut service, socket) = tower_lsp::LspService::new(super::super::AlLsp::new);
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        let response = service.call(request).await.unwrap().unwrap();
        assert!(response.is_ok(), "{response:?}");
        let server = service.inner();
        let mut sent = SentNotifications::start(socket, server.client.clone());
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        let broken = |n: usize, body: &str| {
            format!(
                "codeunit {} Ghost{n}\n{{\n    procedure Broken(\n    begin\n{body}    end;\n}}\n",
                50100 + n
            )
        };
        let uris: Vec<Url> = (0..3)
            .map(|n| Url::parse(&format!("file:///proj/Ghost{n}.Codeunit.al")).unwrap())
            .collect();
        for (n, uri) in uris.iter().enumerate() {
            let text = broken(n, "");
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text.clone(), 1)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, uri, &text);
        }

        // The pass reads the semantic cache after its native compute, so it
        // waits here while the test holds the cache.
        let semantic = server.semantic_diagnostic_cache.lock().await;
        let syntax_read = || al_analysis::queries::pass_rows::pass_work(&server.workspace).syntax;
        let before = syntax_read();
        let pass = tokio::spawn({
            let workspace = Arc::clone(&server.workspace);
            let client = server.client.clone();
            let cache = Arc::clone(&server.semantic_diagnostic_cache);
            let published = Arc::clone(&server.workspace_diagnostic_uris);
            let session = server.session.clone();
            async move {
                publish_workspace_diagnostics_parts(
                    workspace, client, cache, published, None, &session,
                )
                .await
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while syntax_read() == before {
            assert!(
                std::time::Instant::now() < deadline,
                "the pass did not compute"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // What `did_change` does under the write lock.
        let edited = broken(0, "        Message('typed');\n");
        let edit = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let _generation = server.workspace.generation_lock.write().await;
            server
                .workspace
                .documents
                .open_with_client_version(uris[0].clone(), edited.clone(), 2)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, &uris[0], &edited);
        })
        .await;
        drop(semantic);
        assert!(edit.is_ok(), "the edit waited for the project pass");
        assert!(pass.await.unwrap(), "the pass publishes");

        let sent_uris: Vec<Url> = sent.sent().await.into_iter().map(|(uri, _)| uri).collect();
        assert_eq!(sent_uris, uris, "every file is sent once");
        assert!(server
            .workspace_diagnostic_uris
            .lock()
            .await
            .contains(&uris[0]));
    }
}
