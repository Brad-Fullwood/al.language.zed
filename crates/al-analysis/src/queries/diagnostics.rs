//! Transport-agnostic syntax and native semantic diagnostics query.
//!
//! Consolidates the parse+lint+config-filter pattern that was previously
//! duplicated across `al-lsp/src/server.rs` (schedule_diagnostics) and
//! `al-lsp/src/diagnostics.rs` (compute_diagnostics + publish_diagnostics).
//!
//! Uses the DocumentStore parse cache (`parsing::get_or_parse`) and falls back
//! to a direct parse only when the document is not in the store.

use url::Url;

use al_project::config::AlConfig;
use al_workspace::Workspace;

pub const ARCHITECTURE_LAYER_VIOLATION: &str = "AL-NL009";

#[derive(Debug, Clone)]
pub struct NativeWorkspaceLintRuleInfo {
    pub code: &'static str,
    pub name: &'static str,
    pub severity: SyntaxDiagnosticSeverity,
    pub description: &'static str,
}

const WORKSPACE_LINT_RULES: &[NativeWorkspaceLintRuleInfo] = &[
    NativeWorkspaceLintRuleInfo {
        code: super::obsolete_usage::OBSOLETE_USAGE,
        name: "obsolete-symbol-usage",
        severity: SyntaxDiagnosticSeverity::Warning,
        description: "A call resolves unambiguously by name to obsolete workspace or package \
                      procedures.",
    },
    NativeWorkspaceLintRuleInfo {
        code: ARCHITECTURE_LAYER_VIOLATION,
        name: "architecture-layer-violation",
        severity: SyntaxDiagnosticSeverity::Warning,
        description: "A built-in or .alarch.json architecture boundary is violated.",
    },
];

#[must_use]
pub fn native_workspace_lint_rules() -> &'static [NativeWorkspaceLintRuleInfo] {
    WORKSPACE_LINT_RULES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SyntaxDiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SyntaxDiagnostic {
    pub message: String,
    /// Source range (0-indexed lines, UTF-16 code unit columns — LSP-ready).
    pub range: crate::queries::Range,
    pub severity: SyntaxDiagnosticSeverity,
    /// Diagnostic code, e.g. `"syntax"` or `"AL-NL001"`.
    pub code: String,
    /// Source label, e.g. `"al"` or `"al-lint"`.
    pub source: String,
}

/// Compute syntax and lint diagnostics for a single document.
///
/// Uses the DocumentStore parse cache when the document is present; falls back
/// to a direct parse on a cache miss so callers that pre-populate the store
/// (e.g. `did_open` / `did_change`) get a zero-cost cache hit.
///
/// Lint results are filtered by `config.is_lint_rule_enabled`. The result joins
/// file-local `al_syntax` rules with project-semantic and resolved
/// call/event-stack checks from the shared native workspace engine.
///
/// Returns a transport-agnostic `Vec<SyntaxDiagnostic>`. The caller is
/// responsible for converting to LSP `Diagnostic` values.
pub fn syntax_diagnostics(
    workspace: &Workspace,
    uri: &Url,
    config: &AlConfig,
) -> Vec<SyntaxDiagnostic> {
    syntax_diagnostics_at_root(workspace, uri, config, None)
}

/// The diagnostic a lint source emits when it could not run at all.
///
/// `AL-NL000` is the anchor code: the finding is about the analysis, not about
/// the AL at that position, so it carries the default range.
fn analysis_failed(message: String) -> SyntaxDiagnostic {
    SyntaxDiagnostic {
        message,
        range: crate::queries::Range::default(),
        severity: SyntaxDiagnosticSeverity::Error,
        code: "AL-NL000".to_string(),
        source: "al-native".to_string(),
    }
}

impl From<super::native_check::NativeSeverity> for SyntaxDiagnosticSeverity {
    fn from(severity: super::native_check::NativeSeverity) -> Self {
        match severity {
            super::native_check::NativeSeverity::Error => SyntaxDiagnosticSeverity::Error,
            super::native_check::NativeSeverity::Warning => SyntaxDiagnosticSeverity::Warning,
        }
    }
}

impl From<super::transaction_lint::WorkspaceLintSeverity> for SyntaxDiagnosticSeverity {
    fn from(severity: super::transaction_lint::WorkspaceLintSeverity) -> Self {
        use super::transaction_lint::WorkspaceLintSeverity as Lint;
        match severity {
            Lint::Error => SyntaxDiagnosticSeverity::Error,
            Lint::Warning => SyntaxDiagnosticSeverity::Warning,
            Lint::Info => SyntaxDiagnosticSeverity::Info,
            Lint::Hint => SyntaxDiagnosticSeverity::Hint,
        }
    }
}

pub fn syntax_diagnostics_at_root(
    workspace: &Workspace,
    uri: &Url,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
) -> Vec<SyntaxDiagnostic> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return vec![analysis_failed(format!(
            "Diagnostics could not be computed because document '{uri}' is not loaded"
        ))];
    };

    let mut diagnostics = collect_diagnostics_from_tree(&tree, &text, config);
    if let Ok(path) = uri.to_file_path() {
        diagnostics.extend(per_file_pass(workspace, config, project_root, true, &path));
    }
    diagnostics
}

/// [`syntax_diagnostics_at_root`] without the transaction rules, which need
/// the resolved call graph. Pair with [`transaction_diagnostics_for_uri`].
pub fn syntax_diagnostics_fast_at_root(
    workspace: &Workspace,
    uri: &Url,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
) -> Vec<SyntaxDiagnostic> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return vec![analysis_failed(format!(
            "Diagnostics could not be computed because document '{uri}' is not loaded"
        ))];
    };

    let mut diagnostics = collect_diagnostics_from_tree(&tree, &text, config);
    if let Ok(path) = uri.to_file_path() {
        diagnostics.extend(per_file_pass(workspace, config, project_root, false, &path));
    }
    diagnostics
}

/// Compute syntax/lint diagnostics for every indexed workspace file.
///
/// Walks the [`FileIndex`](al_source::file_index::FileIndex) cached parse trees
/// (`iter_parsed`) and runs the **same** `collect_diagnostics_from_tree` pass
/// used for a single document, so a file's workspace-scope diagnostics match its
/// per-document diagnostics exactly. Crucially this reuses each file's already
/// cached tree — no file is re-parsed — which keeps the project-wide pass cheap
/// even on large workspaces.
///
/// Background (never-opened) files and open documents both appear here because
/// `on_document_change` mirrors every open/edited buffer into the file index.
/// Callers that also want bridge/semantic diagnostics for open documents should
/// layer those on top (see the LSP `workspace/diagnostic` handler).
///
/// Returns `(path, diagnostics)` for every indexed file, including files with no
/// diagnostics — the caller decides whether to drop empty entries.
pub fn workspace_syntax_diagnostics(
    workspace: &Workspace,
    config: &AlConfig,
) -> Result<Vec<(std::path::PathBuf, Vec<SyntaxDiagnostic>)>, super::WorkspaceQueryError> {
    workspace_syntax_diagnostics_at_root(workspace, config, None)
}

pub fn workspace_syntax_diagnostics_at_root(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
) -> Result<Vec<(std::path::PathBuf, Vec<SyntaxDiagnostic>)>, super::WorkspaceQueryError> {
    let files = project_snapshot(workspace)?;
    workspace_syntax_diagnostics_of(
        workspace,
        files,
        config,
        project_root,
        TransactionRules::Include,
    )
}

/// Whether a project pass includes `AL-NL003` and `AL-NL004`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionRules {
    /// Include them, building the dependency source index first when it is
    /// not built.
    Include,
    /// Leave them out. They read the resolved call graph, which needs the
    /// dependency source index, and building it from the packages of a
    /// project that depends on Base Application with source takes tens of
    /// seconds.
    Skip,
}

/// Whether a pass with [`TransactionRules::Include`] would wait for the
/// dependency source index: the transaction rules are on and the index of
/// the loaded packages is not built.
#[must_use]
pub fn transaction_rules_wait_for_index(workspace: &Workspace, config: &AlConfig) -> bool {
    config.enable_native_lint
        && [
            super::transaction_lint::COMMIT_AFTER_DATABASE_CHANGE,
            super::transaction_lint::DATABASE_WRITE_IN_TRY_STACK,
        ]
        .iter()
        .any(|code| config.is_lint_rule_enabled(code))
        && !workspace.dependency_source_index_is_ready()
}

/// The parse entry of every indexed file, in path order, read in one
/// workspace generation. A caller that holds the generation read guard while
/// it takes the snapshot can release the guard before
/// [`workspace_syntax_diagnostics_of`] computes from it.
pub fn project_snapshot(
    workspace: &Workspace,
) -> Result<Vec<al_workspace::IndexedFile>, super::WorkspaceQueryError> {
    crate::workspace_sources::coherent_entries(workspace).map_err(super::WorkspaceQueryError::from)
}

/// Parse errors and file-local lint for a [`project_snapshot`]. On a cold
/// start the editor can show these before the cross-file checks finish.
/// The full pass reuses each unchanged file's findings.
pub fn file_diagnostics_of(
    workspace: &Workspace,
    files: Vec<al_workspace::IndexedFile>,
    config: &AlConfig,
) -> Result<Vec<(std::path::PathBuf, Vec<SyntaxDiagnostic>)>, super::WorkspaceQueryError> {
    // A file's parse errors and lint findings read its text and tree alone,
    // which the per file key holds. They are kept with every lint rule on,
    // and the configuration picks the rules on each read.
    let cache = native_pass_cache(workspace);
    // The walk stops between files once the request is cancelled.
    let found = super::pass_rows::per_file(&cache.syntax, (), &files, |file| {
        if al_project::cancel::cancelled() {
            return Err(super::WorkspaceQueryError::Cancelled);
        }
        super::pass_rows::note(workspace, super::pass_rows::Work::Syntax, 1);
        Ok(all_diagnostics_from_tree(&file.entry.1, &file.entry.0))
    })?;
    Ok(files
        .into_iter()
        .zip(found)
        .map(|(file, diagnostics)| (file.path, enabled_diagnostics(&diagnostics, config)))
        .collect())
}

/// [`workspace_syntax_diagnostics_at_root`] over the files of a
/// [`project_snapshot`]. The native rules read the live workspace, so a
/// result computed while an edit landed mixes two generations: the caller
/// compares the generation revision before and after and drops it when it
/// moved.
pub fn workspace_syntax_diagnostics_of(
    workspace: &Workspace,
    files: Vec<al_workspace::IndexedFile>,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
    transactions: TransactionRules,
) -> Result<Vec<(std::path::PathBuf, Vec<SyntaxDiagnostic>)>, super::WorkspaceQueryError> {
    let mut results = file_diagnostics_of(workspace, files, config)?;
    let mut native_by_file: std::collections::HashMap<std::path::PathBuf, Vec<SyntaxDiagnostic>> =
        std::collections::HashMap::new();
    let pass = match transactions {
        TransactionRules::Include => NativePass::Full,
        TransactionRules::Skip => NativePass::WithoutTransactions,
    };
    for (path, diagnostic) in cached_pass(workspace, config, project_root, pass)
        .iter()
        .cloned()
    {
        native_by_file.entry(path).or_default().push(diagnostic);
    }
    for (path, diagnostics) in &mut results {
        if let Some(mut native) = native_by_file.remove(path) {
            diagnostics.append(&mut native);
        }
    }
    // A semantic finding should normally point at an indexed file already in
    // `results`; retain it even if a concurrently removed parse entry made the
    // local syntax pass miss that path.
    results.extend(native_by_file);
    Ok(results)
}

/// Compute every native workspace-level semantic/transaction diagnostic.
///
/// This is the bridge-free validation layer shared by editor diagnostics and
/// native build gating. It combines object/project checks (`AL-NC*`) with the
/// resolved call/event-stack transaction rules (`AL-NL003/4`).
#[must_use]
pub fn native_workspace_diagnostics(
    workspace: &Workspace,
    config: &AlConfig,
) -> Vec<(std::path::PathBuf, SyntaxDiagnostic)> {
    native_workspace_diagnostics_at_root(workspace, config, None)
}

/// The package tables of the binding pass, built once per package generation
/// of the symbol index and shared by every request until the packages change.
///
/// Packages are in `workspace.symbols`. The `workspace` entries there are left
/// out: only a call graph build refreshes them, so after an edit they still
/// held a removed field and hid its AL0132 until the next build. Workspace
/// objects are layered on top per request, from the cached parse trees.
fn package_binding_symbols(
    workspace: &Workspace,
) -> std::sync::Arc<al_emit::binding::BindingSymbols> {
    let cache = native_pass_cache(workspace);
    // Read before the entries, so a package load during the build leaves the
    // stored table older than the index and the next request builds again.
    let generation = workspace.symbols.package_generation();
    let mut slot = cache
        .binding_packages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((stored, symbols)) = slot.as_ref() {
        if *stored == generation {
            return std::sync::Arc::clone(symbols);
        }
    }
    let mut symbols = al_emit::binding::BindingSymbols::new();
    for entry in workspace.symbols.all_entries() {
        if !al_symbols::source_availability::is_workspace_package(&entry.package) {
            symbols.add_entry(&entry);
        }
    }
    cache
        .binding_package_builds
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let symbols = std::sync::Arc::new(symbols);
    *slot = Some((generation, std::sync::Arc::clone(&symbols)));
    symbols
}

/// How many times the package part of the binding pass has been built for
/// `workspace`. For tests.
#[doc(hidden)]
#[must_use]
pub fn package_binding_table_builds(workspace: &Workspace) -> usize {
    native_pass_cache(workspace)
        .binding_package_builds
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// `AL0118` and `AL0132` from the tree-based binding pass in `al-emit`, the
/// same pass the native build uses to refuse a project. Declarations come from
/// the workspace symbol table, which holds the workspace objects and the loaded
/// packages, so no .NET bridge is involved. Positions are zero based UTF-16, as
/// LSP expects.
fn native_binding_diagnostics(
    workspace: &Workspace,
    config: &AlConfig,
    only: Option<&std::path::Path>,
) -> Vec<(std::path::PathBuf, SyntaxDiagnostic)> {
    let wanted = ["AL0118", "AL0132"];
    if !wanted.iter().any(|code| config.is_lint_rule_enabled(code)) {
        return Vec::new();
    }
    // The workspace tables are layered on the package tables once per
    // version of either, so an edit that leaves every table as it was binds
    // against the stored layer.
    let facts = super::native_facts::facts(workspace);
    let packages = package_binding_symbols(workspace);
    // The tables each file declares, compared by value: an edit that ends
    // with the tables it began with keeps the layer below and the bound files
    // above it.
    let tables = super::pass_rows::Equal(super::native_facts::memo(
        workspace,
        "binding table entries",
        facts.tables_version,
        true,
        || {
            facts
                .files
                .iter()
                .filter(|(_, file)| !file.tables.is_empty())
                .map(|(path, file)| (path.clone(), file.tables_json().to_string()))
                .collect::<Vec<_>>()
        },
    ));
    let key = (
        super::pass_rows::Same(std::sync::Arc::clone(&packages)),
        super::pass_rows::Equal(std::sync::Arc::clone(&tables.0)),
    );
    let symbols = super::native_facts::memo(workspace, "binding tables", key, true, || {
        let mut symbols =
            al_emit::binding::BindingSymbols::layered_on(std::sync::Arc::clone(&packages));
        for file in facts.files.values() {
            for entry in &file.tables {
                symbols.add_entry(entry);
            }
        }
        symbols
    });
    // Every file declares symbols, but only the files asked for are bound.
    let files: Vec<al_workspace::IndexedFile> = facts
        .files
        .iter()
        .filter(|(path, _)| {
            only.is_none_or(|only| path.as_path() == only)
                && workspace
                    .file_index
                    .object_infos
                    .contains_key(path.as_path())
        })
        .map(|(path, file)| al_workspace::IndexedFile {
            path: path.clone(),
            entry: std::sync::Arc::clone(file.entry()),
            objects: Vec::new(),
        })
        .collect();
    let bind = |file: &al_workspace::IndexedFile| {
        if al_project::cancel::cancelled() {
            return Err(());
        }
        super::pass_rows::note(workspace, super::pass_rows::Work::Bound, 1);
        Ok(bound_file(&symbols, file))
    };
    // A file's findings read its text and tree, which the per file key
    // holds, and the tables it binds against, built from the package tables
    // and the workspace tables that the inputs key holds.
    // They are kept with both rules on, and the configuration picks the
    // rules on each read.
    let found = match only {
        Some(_) => files
            .iter()
            .map(|file| bind(file).map(std::sync::Arc::new))
            .collect(),
        None => super::pass_rows::per_file(
            &native_pass_cache(workspace).bound,
            (
                super::pass_rows::Same(std::sync::Arc::clone(&packages)),
                tables,
            ),
            &files,
            bind,
        ),
    };
    let Ok(found) = found else {
        return Vec::new();
    };
    files
        .iter()
        .zip(found)
        .flat_map(|(file, findings)| {
            findings
                .iter()
                .filter(|finding| config.is_lint_rule_enabled(&finding.code))
                .map(|finding| (file.path.clone(), finding.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The binding findings of `file` against `symbols`, every rule on.
fn bound_file(
    symbols: &al_emit::binding::BindingSymbols,
    file: &al_workspace::IndexedFile,
) -> Vec<SyntaxDiagnostic> {
    let (source, tree) = (file.entry.0.as_str(), &file.entry.1);
    al_emit::binding::bind_tree(symbols, &file.path.to_string_lossy(), source, tree)
        .into_iter()
        .map(|finding| {
            let position = |line: u32, column: u32| crate::queries::Position {
                line: line.saturating_sub(1),
                character: column.saturating_sub(1),
            };
            SyntaxDiagnostic {
                message: finding.message,
                range: crate::queries::Range {
                    start: position(finding.line, finding.column),
                    end: position(finding.end_line, finding.end_column),
                },
                severity: SyntaxDiagnosticSeverity::Error,
                code: finding.code.to_string(),
                source: "al-native".to_string(),
            }
        })
        .collect()
}

pub fn native_workspace_diagnostics_at_root(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
) -> Vec<(std::path::PathBuf, SyntaxDiagnostic)> {
    cached_pass(workspace, config, project_root, NativePass::Full).to_vec()
}

/// Which workspace-wide pass a cached result holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativePass {
    Full,
    WithoutTransactions,
}

/// The inputs a cached pass result was computed from. The passes read the
/// workspace, the symbols, the configuration, the project root and its
/// `.alarch.json`. The stamp holds the workspace generation, the call graph
/// invalidation revision and the dependency package files, the inputs
/// [`Workspace::cached_project_pass`] uses: a symbol package download
/// invalidates the call graph without a new generation. The symbol index
/// generation is left out: the call graph build inside the transaction pass
/// rewrites the workspace entries and bumps it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NativePassKey {
    pass: NativePass,
    stamp: al_workspace::ProjectPassStamp,
    project_root: Option<std::path::PathBuf>,
    arch_config_modified: Option<std::time::SystemTime>,
    config: String,
}

type NativePassResult = std::sync::Arc<Vec<(std::path::PathBuf, SyntaxDiagnostic)>>;

/// One result per key. Concurrent requests for a key share the cell, and
/// `OnceLock::get_or_init` makes the later ones wait for the first.
type NativePassCell = std::sync::Arc<std::sync::OnceLock<NativePassResult>>;

/// A key, the file its single-file pass was for, and the findings once the
/// pass finished with the open document text they were computed from.
type SingleFileEntry = (NativePassKey, std::path::PathBuf, Option<SingleFileResult>);

/// The findings of one single-file pass. Text supplied to the daemon for a
/// path outside the project replaces the document without a new stamp, so
/// the stored findings hold only while the document text is the same `Arc`.
type SingleFileResult = (
    Option<std::sync::Arc<String>>,
    std::sync::Arc<Vec<SyntaxDiagnostic>>,
);

fn same_text(a: Option<&std::sync::Arc<String>>, b: Option<&std::sync::Arc<String>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// What a file's binding findings read besides the file: the tables of the
/// packages and the tables the workspace files declare.
type BindingInputs = (
    super::pass_rows::Same<al_emit::binding::BindingSymbols>,
    super::pass_rows::Equal<Vec<(std::path::PathBuf, String)>>,
);

/// Cached pass results for one stamp, stored in
/// [`Workspace::native_diagnostics_cache`].
#[derive(Default)]
pub(super) struct NativePassCache {
    entries: std::sync::Mutex<Vec<(NativePassKey, NativePassCell)>>,
    /// The literals compiled for the last caller or reference search.
    /// Only their names are cached. Each request still checks current file text.
    pub(super) identifier_filter: std::sync::Mutex<Option<std::sync::Arc<super::IdentifierFilter>>>,
    /// The file each key's single-file computation was for, and its result
    /// once computed. A repeat for that file reads the result. A request for a
    /// second file under the same key runs the workspace-wide pass instead.
    single_file: std::sync::Mutex<Vec<SingleFileEntry>>,
    /// The package part of the binding pass and the package generation it was
    /// built from. See [`package_binding_symbols`].
    binding_packages:
        std::sync::Mutex<Option<(u64, std::sync::Arc<al_emit::binding::BindingSymbols>)>>,
    /// Workspace-wide passes run, across threads.
    #[cfg(test)]
    runs: std::sync::atomic::AtomicUsize,
    /// Single-file passes run.
    #[cfg(test)]
    single_file_runs: std::sync::atomic::AtomicUsize,
    /// Builds of the package part of the binding pass.
    binding_package_builds: std::sync::atomic::AtomicUsize,
    /// The per-file facts of the native rules and their stored results.
    pub(super) facts: super::native_facts::FactsCache,
    /// The files each part of the project passes read.
    pub(super) work: super::pass_rows::WorkCounts,
    /// The parse errors and lint findings of each file, every rule on. See
    /// [`workspace_syntax_diagnostics_at_root`].
    pub(super) syntax: std::sync::Mutex<super::pass_rows::PerFile<(), Vec<SyntaxDiagnostic>>>,
    /// The binding findings of each file, both rules on. See
    /// `native_binding_diagnostics`.
    pub(super) bound:
        std::sync::Mutex<super::pass_rows::PerFile<BindingInputs, Vec<SyntaxDiagnostic>>>,
    /// The calls to obsolete procedures in each file. See
    /// `obsolete_usage::obsolete_usages_in`.
    pub(super) obsolete: std::sync::Mutex<
        super::pass_rows::PerFile<
            super::obsolete_usage::ObsoleteInputs,
            Vec<super::obsolete_usage::ObsoleteUsageFinding>,
        >,
    >,
    /// The architecture violations of each file. See `arch_lint::arch_lint_in`.
    pub(super) arch:
        std::sync::Mutex<super::pass_rows::PerFile<String, Vec<super::arch_lint::ArchViolation>>>,
    /// The declarations of each file the code lens counts read. See
    /// `code_lens::references::reference_counts_per_file`.
    pub(super) lens_declarations: std::sync::Mutex<
        super::pass_rows::PerFile<(), super::code_lens::references::FileDeclarations>,
    >,
    /// Literal event subscriptions, independent of the publisher's current name.
    pub(super) subscriptions:
        std::sync::Mutex<super::pass_rows::PerFile<(), Vec<super::events::Subscription>>>,
    /// The call sites of each file the code lens counts read.
    pub(super) lens_sites: std::sync::Mutex<
        super::pass_rows::PerFile<
            super::code_lens::references::SiteInputs,
            super::code_lens::references::FileSites,
        >,
    >,
    /// The transaction effects of each workspace file. See
    /// `compute_transaction_lints`.
    pub(super) effects:
        std::sync::Mutex<super::pass_rows::PerFile<(), Vec<super::transaction_lint::ObjectSites>>>,
}

/// Run a workspace-wide pass once per stamp. Publishing diagnostics for N
/// files asks for the same pass N times, and each run walks the whole
/// workspace.
fn native_pass_key(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
    pass: NativePass,
) -> NativePassKey {
    NativePassKey {
        pass,
        stamp: workspace.project_pass_stamp(),
        project_root: project_root.map(std::path::Path::to_path_buf),
        arch_config_modified: project_root.and_then(|root| {
            std::fs::metadata(root.join(".alarch.json"))
                .and_then(|metadata| metadata.modified())
                .ok()
        }),
        config: format!("{config:?}"),
    }
}

pub(super) fn native_pass_cache(workspace: &Workspace) -> std::sync::Arc<NativePassCache> {
    {
        let mut slot = workspace
            .native_diagnostics_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = slot
            .clone()
            .and_then(|any| any.downcast::<NativePassCache>().ok());
        match existing {
            Some(cache) => cache,
            None => {
                let cache = std::sync::Arc::new(NativePassCache::default());
                *slot = Some(cache.clone());
                cache
            }
        }
    }
}

/// The native findings of one file.
///
/// A current workspace-wide result is filtered when one is cached. The first
/// request of a generation computes the findings of this file alone. The
/// rules that need every file read the per-file facts kept in
/// [`super::native_facts`], which recompute only the files parsed since the
/// last pass, and their stored results, which hold while the object records,
/// procedure declarations, tables, packages and configuration files are
/// unchanged. A request for a second file in the same generation, such as
/// several files opened at start-up, runs the workspace-wide pass once and
/// the rest read it.
fn per_file_pass(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
    transactions: bool,
    path: &std::path::Path,
) -> Vec<SyntaxDiagnostic> {
    let pass = if transactions {
        NativePass::Full
    } else {
        NativePass::WithoutTransactions
    };
    let key = native_pass_key(workspace, config, project_root, pass);
    let cache = native_pass_cache(workspace);
    let cached = cache
        .entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(stored, _)| *stored == key)
        .and_then(|(_, cell)| cell.get().cloned());
    if let Some(result) = cached {
        return result
            .iter()
            .filter(|(finding_path, _)| finding_path == path)
            .map(|(_, diagnostic)| diagnostic.clone())
            .collect();
    }
    let text = Url::from_file_path(path)
        .ok()
        .and_then(|uri| workspace.documents.get_text_arc(&uri));
    {
        let mut single_file = cache
            .single_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        single_file.retain(|(stored, _, _)| stored.stamp == key.stamp);
        match single_file.iter().find(|(stored, _, _)| *stored == key) {
            Some((_, earlier, _)) if earlier != path => {
                drop(single_file);
                return cached_pass(workspace, config, project_root, pass)
                    .iter()
                    .filter(|(finding_path, _)| finding_path == path)
                    .map(|(_, diagnostic)| diagnostic.clone())
                    .collect();
            }
            Some((_, _, Some((stored_text, result))))
                if same_text(stored_text.as_ref(), text.as_ref()) =>
            {
                return result.as_ref().clone();
            }
            // The first request for this file is still computing, or the
            // document text changed under the same stamp.
            Some(_) => {}
            None => single_file.push((key.clone(), path.to_path_buf(), None)),
        }
    }
    #[cfg(test)]
    cache
        .single_file_runs
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let result: Vec<SyntaxDiagnostic> = native_workspace_diagnostics_impl(
        workspace,
        config,
        project_root,
        transactions,
        Some(path),
    )
    .into_iter()
    .filter_map(|(finding_path, diagnostic)| (finding_path == path).then_some(diagnostic))
    .collect();
    let mut single_file = cache
        .single_file
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A cancelled walk stopped part way, so its result is not kept. The
    // placeholder goes too, so the next request for this file runs again.
    if al_project::cancel::cancelled() {
        single_file.retain(|(stored, earlier, result)| {
            !(*stored == key && earlier == path && result.is_none())
        });
        return result;
    }
    if let Some(entry) = single_file
        .iter_mut()
        .find(|(stored, earlier, _)| *stored == key && earlier == path)
    {
        entry.2 = Some((text, std::sync::Arc::new(result.clone())));
    }
    result
}

fn cached_pass(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
    pass: NativePass,
) -> NativePassResult {
    // Read the stamps before the pass runs, so an edit made during the run
    // leaves the entry stale instead of labelling old results as new.
    if al_project::cancel::cancelled() {
        return NativePassResult::default();
    }
    let key = native_pass_key(workspace, config, project_root, pass);
    let cache = native_pass_cache(workspace);
    let cell = {
        let mut entries = cache
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|(stored, _)| stored.stamp == key.stamp);
        match entries.iter().find(|(stored, _)| *stored == key) {
            Some((_, cell)) => cell.clone(),
            None => {
                let cell = NativePassCell::default();
                entries.push((key, cell.clone()));
                cell
            }
        }
    };
    // Other requests may wait on this cell and read its result, so the pass
    // runs to the end even when the request that started it is cancelled.
    let uncancelled = al_project::cancel::CancelFlag::default();
    cell.get_or_init(|| {
        // Counts the walks over the files. A full pass reuses the walk of the
        // pass without the transaction rules.
        #[cfg(test)]
        if pass == NativePass::WithoutTransactions {
            cache
                .runs
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        al_project::cancel::run_with(&uncancelled, || {
            std::sync::Arc::new(match pass {
                // The rules other than the transaction rules come from their
                // own cached pass, so a project published first without the
                // transaction rules does not compute them twice.
                NativePass::Full => {
                    let mut found = cached_pass(
                        workspace,
                        config,
                        project_root,
                        NativePass::WithoutTransactions,
                    )
                    .to_vec();
                    if config.enable_native_lint {
                        let places = FindingPlaces::new(workspace, project_root);
                        found.extend(native_transaction_diagnostics(workspace, config, &places));
                    }
                    found
                }
                NativePass::WithoutTransactions => {
                    native_workspace_diagnostics_impl(workspace, config, project_root, false, None)
                }
            })
        })
    })
    .clone()
}

/// `AL-NL003` and `AL-NL004` from the resolved call graph.
///
/// This is the one native pass whose cost does not follow the edit. It builds
/// a fully resolved call graph that includes every dependency package's
/// source summaries, so a project that loads BaseApp with source (9908 files
/// in the journey project) pays seconds on each call in a debug build.
fn native_transaction_diagnostics(
    workspace: &Workspace,
    config: &AlConfig,
    places: &FindingPlaces<'_>,
) -> Vec<(std::path::PathBuf, SyntaxDiagnostic)> {
    let mut diagnostics = Vec::new();
    let transaction_rules_enabled = [
        super::transaction_lint::COMMIT_AFTER_DATABASE_CHANGE,
        super::transaction_lint::DATABASE_WRITE_IN_TRY_STACK,
    ]
    .iter()
    .any(|code| config.is_lint_rule_enabled(code));
    if transaction_rules_enabled {
        match super::transaction_lint::transaction_lints(workspace) {
            Ok(findings) => {
                for finding in findings {
                    if !config.is_lint_rule_enabled(finding.code) {
                        continue;
                    }
                    let severity = SyntaxDiagnosticSeverity::from(finding.severity);
                    diagnostics.push((
                        finding.file,
                        SyntaxDiagnostic {
                            message: finding.message,
                            range: finding.range,
                            severity,
                            code: finding.code.to_string(),
                            source: "al-native".to_string(),
                        },
                    ));
                }
            }
            // A cancelled request reads no result.
            Err(al_workspace::CallGraphBuildError::SourceGraph(
                al_insight::calls::SourceGraphError::Cancelled,
            )) => {}
            Err(error) => {
                diagnostics.push((
                    places.anchor(),
                    analysis_failed(format!(
                        "Resolved transaction analysis could not be completed: {error}"
                    )),
                ));
            }
        }
    }

    diagnostics
}

/// The transaction findings (`AL-NL003/4`) that belong to one document.
/// [`syntax_diagnostics_fast_at_root`] leaves them out so a caller can publish
/// the cheap findings first and these when they are ready.
#[must_use]
pub fn transaction_diagnostics_for_uri(
    workspace: &Workspace,
    uri: &Url,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
) -> Vec<SyntaxDiagnostic> {
    let Ok(path) = uri.to_file_path() else {
        return Vec::new();
    };
    if !config.enable_native_lint {
        return Vec::new();
    }
    // `transaction_lints` keeps its result in `Workspace::cached_project_pass`,
    // so only the conversion to diagnostics runs per request.
    let places = FindingPlaces::new(workspace, project_root);
    native_transaction_diagnostics(workspace, config, &places)
        .into_iter()
        .filter_map(|(finding_path, diagnostic)| (finding_path == path).then_some(diagnostic))
        .collect()
}

/// The native workspace rules. With `only`, the result is limited to the
/// findings of that file, and the rules whose per-file work is independent
/// (binding, obsolete calls) run that work for `only` alone. Their
/// project-wide inputs are still read from every file, so each finding is the
/// same as in the run without `only`.
fn native_workspace_diagnostics_impl(
    workspace: &Workspace,
    config: &AlConfig,
    project_root: Option<&std::path::Path>,
    transaction: bool,
    only: Option<&std::path::Path>,
) -> Vec<(std::path::PathBuf, SyntaxDiagnostic)> {
    if !config.enable_native_lint {
        return Vec::new();
    }

    let mut diagnostics = Vec::new();
    let places = FindingPlaces::new(workspace, project_root);
    let semantic_findings = super::native_check::native_semantic_checks(workspace, project_root);
    if al_project::cancel::cancelled() {
        return Vec::new();
    }
    let findings: Vec<_> = semantic_findings
        .into_iter()
        .filter(|finding| config.is_lint_rule_enabled(finding.code))
        .map(|finding| {
            let path = finding
                .file
                .as_deref()
                .map_or_else(|| places.anchor(), std::path::PathBuf::from);
            (path, finding)
        })
        .filter(|(path, _)| only.is_none_or(|only| path == only))
        .collect();
    let entries = indexed_entries(workspace, findings.iter().map(|(path, _)| path));
    let tables = line_tables(&entries);
    for (path, finding) in findings {
        let location = native_finding_range(&places, &path, &finding, tables.get(&path));
        let severity = SyntaxDiagnosticSeverity::from(finding.severity);
        let (range, severity, message) = match location {
            Ok(range) => (range, severity, finding.message),
            Err(error) => (
                crate::queries::Range::default(),
                SyntaxDiagnosticSeverity::Error,
                format!(
                    "{} Location integrity failure for '{}': {error}",
                    finding.message,
                    path.display()
                ),
            ),
        };
        diagnostics.push((
            path,
            SyntaxDiagnostic {
                message,
                range,
                severity,
                code: finding.code.to_string(),
                source: "al-native".to_string(),
            },
        ));
    }

    diagnostics.extend(native_binding_diagnostics(workspace, config, only));

    if transaction {
        diagnostics.extend(native_transaction_diagnostics(workspace, config, &places));
    }

    if config.is_lint_rule_enabled(super::obsolete_usage::OBSOLETE_USAGE) {
        match super::obsolete_usage::obsolete_usages_in(workspace, only) {
            Ok(findings) => {
                diagnostics.extend(findings.into_iter().map(|finding| {
                    (
                        finding.file,
                        SyntaxDiagnostic {
                            message: finding.message,
                            range: finding.range,
                            severity: SyntaxDiagnosticSeverity::Warning,
                            code: super::obsolete_usage::OBSOLETE_USAGE.to_string(),
                            source: "al-native".to_string(),
                        },
                    )
                }));
            }
            Err(error) => {
                diagnostics.push((
                    places.anchor(),
                    analysis_failed(format!("Obsolete-usage analysis incomplete: {error}")),
                ));
            }
        }
    }

    if config.is_lint_rule_enabled(ARCHITECTURE_LAYER_VIOLATION) {
        let mut arch_config = super::arch_lint::ArchConfig::default();
        if let Some(root) = project_root {
            let path = root.join(".alarch.json");
            match read_arch_config(&path) {
                Ok(Some(config)) => arch_config = config,
                Ok(None) => {}
                Err(message) => {
                    diagnostics.push((
                        path,
                        SyntaxDiagnostic {
                            message: format!("Invalid architecture configuration: {message}"),
                            range: crate::queries::Range::default(),
                            severity: SyntaxDiagnosticSeverity::Error,
                            code: ARCHITECTURE_LAYER_VIOLATION.to_string(),
                            source: "al-native".to_string(),
                        },
                    ));
                    // Built-in rules remain useful, but the invalid custom file
                    // must block native builds and surface in the editor rather
                    // than being treated as an empty configuration.
                }
            }
        }
        match super::arch_lint::arch_lint_in(workspace, &arch_config, only) {
            Ok(violations) => {
                let violations: Vec<_> = violations
                    .into_iter()
                    .map(|violation| (std::path::PathBuf::from(&violation.file), violation))
                    .filter(|(file, _)| only.is_none_or(|only| file == only))
                    .collect();
                let entries = indexed_entries(workspace, violations.iter().map(|(file, _)| file));
                let tables = line_tables(&entries);
                for (file, violation) in violations {
                    let Some(line) = violation.line.checked_sub(1) else {
                        diagnostics.push((
                            file,
                            analysis_failed(format!(
                                    "[{}] Architecture analysis produced an invalid zero source line: {}",
                                    violation.rule_id, violation.message
                                )),
                        ));
                        continue;
                    };
                    let end_character = match tables.get(&file) {
                        Some(lines) => match indexed_line(lines, line as usize) {
                            Some(source) => match u32::try_from(source.encode_utf16().count()) {
                                Ok(length) => length,
                                Err(_) => {
                                    diagnostics.push((
                                        file,
                                        analysis_failed(format!(
                                                "[{}] Architecture diagnostic source line exceeds the LSP position range: {}",
                                                violation.rule_id, violation.message
                                            )),
                                    ));
                                    continue;
                                }
                            },
                            None => {
                                diagnostics.push((
                                    file,
                                    analysis_failed(format!(
                                            "[{}] Architecture diagnostic line {} is outside the indexed source: {}",
                                            violation.rule_id, violation.line, violation.message
                                        )),
                                ));
                                continue;
                            }
                        },
                        None => {
                            diagnostics.push((
                                file,
                                analysis_failed(format!(
                                        "[{}] Architecture diagnostic source is missing from the parse cache: {}",
                                        violation.rule_id, violation.message
                                    )),
                            ));
                            continue;
                        }
                    };
                    diagnostics.push((
                        file,
                        SyntaxDiagnostic {
                            message: format!("[{}] {}", violation.rule_id, violation.message),
                            range: crate::queries::Range {
                                start: crate::queries::Position { line, character: 0 },
                                end: crate::queries::Position {
                                    line,
                                    character: end_character,
                                },
                            },
                            severity: SyntaxDiagnosticSeverity::Warning,
                            code: ARCHITECTURE_LAYER_VIOLATION.to_string(),
                            source: "al-native".to_string(),
                        },
                    ));
                }
            }
            Err(error) => {
                diagnostics.push((
                    places.anchor(),
                    SyntaxDiagnostic {
                        message: format!("Architecture analysis incomplete: {error}"),
                        range: crate::queries::Range::default(),
                        severity: SyntaxDiagnosticSeverity::Error,
                        code: ARCHITECTURE_LAYER_VIOLATION.to_string(),
                        source: "al-native".to_string(),
                    },
                ));
            }
        }
    }

    diagnostics.sort_by(|(path_a, a), (path_b, b)| {
        path_a
            .cmp(path_b)
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
            .then(a.code.cmp(&b.code))
    });
    diagnostics
}

/// The places of one pass's findings, each worked out once per pass: the
/// anchor path of the findings that name no file, and the range of each
/// configuration file a finding names.
struct FindingPlaces<'w> {
    workspace: &'w Workspace,
    project_root: Option<&'w std::path::Path>,
    /// The project's `app.json`, or without a project root the first indexed
    /// file, which needs a walk over the file index.
    anchor: std::cell::OnceCell<std::path::PathBuf>,
    /// The first line range of each configuration file, read from disk.
    configuration: std::cell::RefCell<
        std::collections::HashMap<std::path::PathBuf, Result<crate::queries::Range, String>>,
    >,
}

impl<'w> FindingPlaces<'w> {
    fn new(workspace: &'w Workspace, project_root: Option<&'w std::path::Path>) -> Self {
        Self {
            workspace,
            project_root,
            anchor: std::cell::OnceCell::new(),
            configuration: std::cell::RefCell::default(),
        }
    }

    fn anchor(&self) -> std::path::PathBuf {
        self.anchor
            .get_or_init(|| diagnostic_anchor_path(self.workspace, self.project_root))
            .clone()
    }

    fn configuration_range(&self, path: &std::path::Path) -> Result<crate::queries::Range, String> {
        self.configuration
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| configuration_range(path))
            .clone()
    }
}

fn diagnostic_anchor_path(
    workspace: &Workspace,
    project_root: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if let Some(root) = project_root {
        return root.join("app.json");
    }
    #[cfg(test)]
    tests::count_anchor_walk();
    workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .min()
        // A relative path deliberately makes workspace/LSP URI conversion
        // fail closed if a caller invokes project diagnostics without either
        // a project root or an indexed source.
        .unwrap_or_else(|| std::path::PathBuf::from("app.json"))
}

/// The indexed parse of each of `paths` that the parse cache holds, once per
/// file.
fn indexed_entries<'p>(
    workspace: &Workspace,
    paths: impl Iterator<Item = &'p std::path::PathBuf>,
) -> std::collections::HashMap<std::path::PathBuf, std::sync::Arc<(String, tree_sitter::Tree)>> {
    let mut entries = std::collections::HashMap::new();
    for path in paths {
        if entries.contains_key(path) {
            continue;
        }
        if let Some(entry) = workspace.file_index.cached_parse_entry(path) {
            entries.insert(path.clone(), entry);
        }
    }
    entries
}

/// One line table per file of `entries`, so the ranges of many findings in
/// one file scan its text once.
fn line_tables(
    entries: &std::collections::HashMap<
        std::path::PathBuf,
        std::sync::Arc<(String, tree_sitter::Tree)>,
    >,
) -> std::collections::HashMap<std::path::PathBuf, al_syntax::SourceLines<'_>> {
    entries
        .iter()
        .map(|(path, entry)| {
            #[cfg(test)]
            tests::count_line_table();
            (
                path.clone(),
                al_syntax::SourceLines::new(entry.0.as_bytes()),
            )
        })
        .collect()
}

/// Line `row` of `lines` as `str::lines` gives it: without its `\n` or
/// `\r\n`, and `None` past the last line. An empty text after the final
/// newline is not a line.
fn indexed_line<'a>(lines: &al_syntax::SourceLines<'a>, row: usize) -> Option<&'a str> {
    lines.line_start(row)?;
    if row + 1 == lines.len() && lines.line_bytes(row).is_empty() {
        return None;
    }
    let line = lines.line(row);
    if lines.line_bytes(row).ends_with(b"\r\n") {
        return line.strip_suffix('\r');
    }
    Some(line)
}

/// Where a native finding is shown: the declaration of the object it is
/// about. A file can declare several objects, so the finding's own object is
/// looked up by kind and name; a finding that names no object of the file
/// (a source or configuration error) falls back to the file's first object.
///
/// `lines` is the line table of the file's indexed parse, `None` when the
/// file is not in the parse cache.
fn native_finding_range(
    places: &FindingPlaces<'_>,
    path: &std::path::Path,
    finding: &super::native_check::NativeFinding,
    lines: Option<&al_syntax::SourceLines<'_>>,
) -> Result<crate::queries::Range, String> {
    let workspace = places.workspace;
    if let Some(lines) = lines {
        let info = workspace
            .file_index
            .object_info_named(path, &finding.object_name, Some(&finding.object_type))
            .or_else(|| {
                workspace
                    .file_index
                    .object_infos_in(path)
                    .into_iter()
                    .next()
            })
            .ok_or_else(|| {
                format!(
                    "indexed source has no matching object metadata (workspace generation {})",
                    workspace.generation_revision()
                )
            })?;
        return Ok(ts_range_to_query_range(info.range, lines));
    }

    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
    {
        return Err("AL source is missing from the coherent parse cache".to_string());
    }
    places.configuration_range(path)
}

/// The range of the first line of a configuration file.
fn configuration_range(path: &std::path::Path) -> Result<crate::queries::Range, String> {
    #[cfg(test)]
    tests::count_configuration_read();
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("configuration source cannot be inspected: {error}"))?;
    if !metadata.is_file() {
        return Err("configuration source is not a regular file".to_string());
    }
    if metadata.len() > MAX_ARCH_CONFIG_BYTES {
        return Err(format!(
            "configuration source is {} bytes; maximum accepted size is {} bytes",
            metadata.len(),
            MAX_ARCH_CONFIG_BYTES
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("configuration source cannot be read as UTF-8: {error}"))?;
    let first_line = text.lines().next().unwrap_or_default();
    let end_character = u32::try_from(first_line.encode_utf16().count())
        .map_err(|_| "configuration source line exceeds the LSP position range".to_string())?;
    Ok(crate::queries::Range {
        start: crate::queries::Position {
            line: 0,
            character: 0,
        },
        end: crate::queries::Position {
            line: 0,
            character: end_character,
        },
    })
}

const MAX_ARCH_CONFIG_BYTES: u64 = 1_048_576;

fn read_arch_config(
    path: &std::path::Path,
) -> Result<Option<super::arch_lint::ArchConfig>, String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_ARCH_CONFIG_BYTES {
        return Err(format!(
            "{} is {} bytes; maximum accepted size is {} bytes",
            path.display(),
            metadata.len(),
            MAX_ARCH_CONFIG_BYTES
        ));
    }
    let json = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    super::arch_lint::ArchConfig::from_json(&json)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn collect_diagnostics_from_tree(
    tree: &tree_sitter::Tree,
    text: &str,
    config: &AlConfig,
) -> Vec<SyntaxDiagnostic> {
    enabled_diagnostics(&all_diagnostics_from_tree(tree, text), config)
}

/// The findings of `diagnostics` whose rule `config` enables: every parse
/// error, and the lint findings of the enabled rules, in order.
fn enabled_diagnostics(
    diagnostics: &[SyntaxDiagnostic],
    config: &AlConfig,
) -> Vec<SyntaxDiagnostic> {
    diagnostics
        .iter()
        .filter(|found| found.source != "al-lint" || config.is_lint_rule_enabled(&found.code))
        .cloned()
        .collect()
}

/// [`collect_diagnostics_from_tree`] with every lint rule enabled.
fn all_diagnostics_from_tree(tree: &tree_sitter::Tree, text: &str) -> Vec<SyntaxDiagnostic> {
    let mut diags = Vec::new();

    let lines = al_syntax::SourceLines::new(text.as_bytes());

    for err in al_syntax::AlParser::errors_from_tree(tree, text.as_bytes()) {
        let ts_range = err.range;
        diags.push(SyntaxDiagnostic {
            message: err.message,
            range: ts_range_to_query_range(ts_range, &lines),
            severity: SyntaxDiagnosticSeverity::Error,
            code: err.code.unwrap_or("syntax").to_string(),
            source: "al".to_string(),
        });
    }

    for lint in al_syntax::lint(tree, text) {
        let severity = match lint.severity {
            al_syntax::LintSeverity::Error => SyntaxDiagnosticSeverity::Error,
            al_syntax::LintSeverity::Warning => SyntaxDiagnosticSeverity::Warning,
            al_syntax::LintSeverity::Info => SyntaxDiagnosticSeverity::Info,
            al_syntax::LintSeverity::Hint => SyntaxDiagnosticSeverity::Hint,
        };
        diags.push(SyntaxDiagnostic {
            message: lint.message,
            range: ts_range_to_query_range(lint.range, &lines),
            severity,
            code: lint.code,
            source: "al-lint".to_string(),
        });
    }

    diags
}

/// Converts tree-sitter byte-offset columns to UTF-16 code unit columns for LSP.
fn ts_range_to_query_range(
    r: tree_sitter::Range,
    lines: &al_syntax::SourceLines<'_>,
) -> crate::queries::Range {
    let start_line = lines.line(r.start_point.row);
    let end_line = if r.end_point.row == r.start_point.row {
        start_line
    } else {
        lines.line(r.end_point.row)
    };
    crate::queries::Range {
        start: crate::queries::Position {
            line: r.start_point.row as u32,
            character: al_syntax::byte_col_to_utf16_col(start_line, r.start_point.column),
        },
        end: crate::queries::Position {
            line: r.end_point.row as u32,
            character: al_syntax::byte_col_to_utf16_col(end_line, r.end_point.column),
        },
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use al_workspace::Workspace;

    fn make_workspace_with_text(text: &str) -> (Workspace, Url) {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/test.al").unwrap();
        ws.documents.open(uri.clone(), text.to_string()).unwrap();
        let _ = al_source::parsing::get_or_parse(&ws.documents, &uri);
        (ws, uri)
    }

    #[test]
    fn test_syntax_diagnostics_invalid_al_returns_errors() {
        let src = "codeunit 50100 Test\n{\n    procedure Broken(\n    begin\n    end;\n}\n";
        let (ws, uri) = make_workspace_with_text(src);
        let config = AlConfig::default();
        let diags = syntax_diagnostics(&ws, &uri, &config);
        assert!(
            !diags.is_empty(),
            "expected diagnostics for invalid AL, got none"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.severity == SyntaxDiagnosticSeverity::Error),
            "expected at least one Error-severity diagnostic"
        );
    }

    #[test]
    fn test_syntax_diagnostics_valid_al_returns_empty() {
        let src = "codeunit 50100 MyCodeunit\n{\n    trigger OnRun()\n    begin\n    end;\n}\n";
        let (ws, uri) = make_workspace_with_text(src);
        let config = AlConfig::default();
        let diags = syntax_diagnostics(&ws, &uri, &config);
        assert!(
            diags.is_empty(),
            "expected no diagnostics for valid AL, got: {:?}",
            diags.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_syntax_diagnostics_consistent_across_calls() {
        let src = "codeunit 50100 Test\n{\n    procedure Broken(\n    begin\n    end;\n}\n";
        let (ws, uri) = make_workspace_with_text(src);
        let config = AlConfig::default();
        let first = syntax_diagnostics(&ws, &uri, &config);
        let second = syntax_diagnostics(&ws, &uri, &config);
        assert_eq!(
            first.len(),
            second.len(),
            "consecutive calls must return the same number of diagnostics"
        );
        for (a, b) in first.iter().zip(second.iter()) {
            assert_eq!(a.code, b.code);
            assert_eq!(a.severity, b.severity);
        }
    }

    #[test]
    fn test_syntax_diagnostics_missing_document_is_explicit() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///nonexistent.al").unwrap();
        let config = AlConfig::default();
        let diags = syntax_diagnostics(&ws, &uri, &config);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, "AL-NL000");
        assert_eq!(diags[0].severity, SyntaxDiagnosticSeverity::Error);
        assert!(diags[0].message.contains("not loaded"));
    }

    #[test]
    fn test_workspace_syntax_diagnostics_reports_indexed_file() {
        // A file present only in the FileIndex (never opened as a document) with
        // a syntax error must surface via the workspace-scope pass.
        let ws = Workspace::new();
        let bad = "codeunit 50100 Test\n{\n    procedure Broken(\n    begin\n    end;\n}\n";
        let path = std::path::PathBuf::from("/proj/Bad.al");
        let tree = al_syntax::AlParser::parse_quick(bad).tree;
        ws.file_index
            .add_file_with_tree(path.clone(), bad.to_string(), tree);

        let config = AlConfig::default();
        let results = workspace_syntax_diagnostics(&ws, &config).unwrap();
        let entry = results
            .iter()
            .find(|(p, _)| p == &path)
            .expect("indexed file should appear in workspace diagnostics");
        assert!(
            !entry.1.is_empty(),
            "expected syntax diagnostics for the indexed bad file, got none"
        );
    }

    #[test]
    fn test_workspace_syntax_diagnostics_clean_file_reports_empty() {
        let ws = Workspace::new();
        let good = "codeunit 50100 MyCodeunit\n{\n    trigger OnRun()\n    begin\n    end;\n}\n";
        let path = std::path::PathBuf::from("/proj/Good.al");
        let tree = al_syntax::AlParser::parse_quick(good).tree;
        ws.file_index
            .add_file_with_tree(path.clone(), good.to_string(), tree);

        let config = AlConfig::default();
        let results = workspace_syntax_diagnostics(&ws, &config).unwrap();
        let entry = results
            .iter()
            .find(|(p, _)| p == &path)
            .expect("indexed file should appear in workspace diagnostics");
        assert!(
            entry.1.is_empty(),
            "expected no diagnostics for a clean file, got: {:?}",
            entry.1.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn workspace_diagnostics_reject_missing_cached_parse_instead_of_omitting_file() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/proj/MissingCache.al");
        ws.file_index.files.insert(
            path.clone(),
            r#"codeunit 50100 "Missing Cache" { }"#.to_string(),
        );

        let error = workspace_syntax_diagnostics(&ws, &AlConfig::default()).unwrap_err();
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "the incomplete path must be explicit: {error}"
        );
    }

    #[test]
    fn workspace_diagnostics_include_native_semantic_errors() {
        let ws = Workspace::new();
        let first = r#"codeunit 50100 "First" { }"#;
        let second = r#"codeunit 50100 "Second" { }"#;
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/First.al"),
            first.to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Second.al"),
            second.to_string(),
        );

        let diagnostics = native_workspace_diagnostics(&ws, &AlConfig::default());
        assert_eq!(
            diagnostics
                .iter()
                .filter(|(_, diagnostic)| diagnostic.code == "AL-NC001")
                .count(),
            2,
            "both duplicate declarations must receive a compile/editor diagnostic"
        );
        assert!(diagnostics.iter().all(|(_, diagnostic)| {
            diagnostic.code != "AL-NC001" || diagnostic.severity == SyntaxDiagnosticSeverity::Error
        }));
    }

    /// The duplicate is the second object of its file; the diagnostic sat on
    /// the file's first object, a table that has nothing wrong with it.
    #[test]
    fn a_native_finding_is_placed_on_its_own_object_in_a_multi_object_file() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/First.al"),
            r#"codeunit 50100 "First" { }"#.to_string(),
        );
        let second = std::path::PathBuf::from("/proj/Second.al");
        ws.file_index.add_file(
            second.clone(),
            "table 50200 \"Second Buffer\"\n{\n}\n\ncodeunit 50100 \"Second\"\n{\n}\n".to_string(),
        );

        let diagnostics = native_workspace_diagnostics(&ws, &AlConfig::default());
        let (_, duplicate) = diagnostics
            .iter()
            .find(|(path, diagnostic)| path == &second && diagnostic.code == "AL-NC001")
            .expect("the second file's duplicate codeunit is reported");
        assert_eq!(
            duplicate.range.start.line, 4,
            "on codeunit \"Second\", not the table: {duplicate:?}"
        );
    }

    fn pass_runs(ws: &Workspace) -> usize {
        native_pass_cache(ws)
            .runs
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn three_open_files(ws: &Workspace) -> Vec<Url> {
        let uris: Vec<Url> = ["A", "B", "C"]
            .iter()
            .map(|name| Url::parse(&format!("file:///proj/{name}.al")).unwrap())
            .collect();
        for (index, uri) in uris.iter().enumerate() {
            let text = format!("codeunit {} C{index} {{ }}", 50100 + index);
            ws.documents.open(uri.clone(), text.clone()).unwrap();
            al_workspace::on_document_change(ws, uri, &text);
        }
        uris
    }

    fn single_file_runs(ws: &Workspace) -> usize {
        native_pass_cache(ws)
            .single_file_runs
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn binding_package_builds(ws: &Workspace) -> usize {
        native_pass_cache(ws)
            .binding_package_builds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// An aborted editor pass stops its walk between files and keeps nothing,
    /// so the next pass runs again and sees the whole project.
    #[test]
    fn a_cancelled_pass_stops_and_stores_nothing() {
        let ws = Workspace::new();
        let uris = three_open_files(&ws);
        // A second codeunit 50100, so a complete pass reports AL-NC001.
        let duplicate = Url::parse("file:///proj/D.al").unwrap();
        ws.documents
            .open(duplicate.clone(), "codeunit 50100 D { }".to_string())
            .unwrap();
        al_workspace::on_document_change(&ws, &duplicate, "codeunit 50100 D { }");
        let config = AlConfig::default();

        let flag = al_project::cancel::CancelFlag::default();
        flag.cancel();
        let before = super::super::pass_rows::pass_work(&ws);
        let cancelled = al_project::cancel::run_with(&flag, || {
            syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None)
        });
        assert!(
            cancelled.iter().all(|d| d.code != "AL-NC001"),
            "the cancelled walk went on: {cancelled:?}"
        );
        // No file is read after the cancel: the facts walk stops before its
        // first file, and the per file rules before theirs.
        let read = super::super::pass_rows::pass_work(&ws) - before;
        assert_eq!(
            read,
            super::super::pass_rows::PassWork::default(),
            "files read after the cancel"
        );

        let complete = syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        assert!(
            complete.iter().any(|d| d.code == "AL-NC001"),
            "{complete:?}"
        );
        assert_eq!(single_file_runs(&ws), 2, "the cancelled result was stored");
    }

    /// A repeat request for the same file and stamp reads the
    /// stored result.
    #[test]
    fn a_repeat_single_file_request_reads_the_stored_result() {
        let ws = Workspace::new();
        let uris = three_open_files(&ws);
        let config = AlConfig::default();
        let first = syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        let second = syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        assert_eq!(single_file_runs(&ws), 1);
        assert_eq!(format!("{first:?}"), format!("{second:?}"));
        assert_eq!(pass_runs(&ws), 0);
    }

    /// Text that replaces a document without a new stamp (the daemon's
    /// supplied text) is not answered from the stored result.
    #[test]
    fn a_replaced_document_under_the_same_stamp_runs_again() {
        let ws = Workspace::new();
        let uris = three_open_files(&ws);
        let config = AlConfig::default();
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        ws.documents.close(&uris[0]);
        ws.documents
            .open(uris[0].clone(), "codeunit 50100 C0 { }".to_string())
            .unwrap();
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        assert_eq!(single_file_runs(&ws), 2);
    }

    /// The package part of the binding pass is built once per
    /// symbol index generation, not on each pass.
    #[test]
    fn the_package_binding_table_is_built_once_per_symbol_generation() {
        let ws = Workspace::new();
        let uris = three_open_files(&ws);
        let config = AlConfig::default();
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        al_workspace::on_document_change(&ws, &uris[0], "codeunit 50100 C0 { }");
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        assert_eq!(single_file_runs(&ws), 2);
        assert_eq!(binding_package_builds(&ws), 1);

        ws.symbols.add_entries(&[al_symbols::model::SymbolEntry {
            kind: al_symbols::model::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            ..Default::default()
        }]);
        native_workspace_diagnostics_at_root(&ws, &config, None);
        assert_eq!(binding_package_builds(&ws), 2);
    }

    /// A call graph build rewrites the workspace entries of the symbol index.
    /// The package table built before it stays in use after it.
    #[test]
    fn a_call_graph_build_between_two_passes_keeps_the_package_table() {
        let ws = Workspace::new();
        let uris = three_open_files(&ws);
        let config = AlConfig::default();
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        let text = "codeunit 50100 C0 { procedure Run(Value: Integer) begin end; }";
        ws.documents
            .replace_or_open(uris[0].clone(), text.to_string())
            .unwrap();
        al_workspace::on_document_change(&ws, &uris[0], text);
        drop(ws.get_or_build_call_graph().unwrap());
        syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        assert_eq!(single_file_runs(&ws), 2);
        assert_eq!(binding_package_builds(&ws), 1);
    }

    #[test]
    fn concurrent_requests_share_one_pass() {
        let ws = Workspace::new();
        three_open_files(&ws);
        let config = AlConfig::default();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    barrier.wait();
                    native_workspace_diagnostics_at_root(&ws, &config, None);
                });
            }
        });
        assert_eq!(pass_runs(&ws), 1);
    }

    #[test]
    fn a_call_graph_invalidation_without_a_new_generation_runs_a_new_pass() {
        let ws = Workspace::new();
        three_open_files(&ws);
        let config = AlConfig::default();
        native_workspace_diagnostics_at_root(&ws, &config, None);
        native_workspace_diagnostics_at_root(&ws, &config, None);
        assert_eq!(pass_runs(&ws), 1);

        let generation = ws.generation_revision();
        ws.invalidate_insight_graph();
        assert_eq!(ws.generation_revision(), generation);
        native_workspace_diagnostics_at_root(&ws, &config, None);
        assert_eq!(
            pass_runs(&ws),
            2,
            "a package load invalidates the call graph without a new generation"
        );
    }

    #[test]
    fn workspace_pass_runs_once_per_generation() {
        let ws = Workspace::new();
        let uris: Vec<Url> = ["A", "B", "C"]
            .iter()
            .map(|name| Url::parse(&format!("file:///proj/{name}.al")).unwrap())
            .collect();
        for (index, uri) in uris.iter().enumerate() {
            ws.documents
                .open(
                    uri.clone(),
                    format!("codeunit {} C{index} {{ }}", 50100 + index),
                )
                .unwrap();
            let text = ws.documents.get_text(uri).unwrap();
            al_workspace::on_document_change(&ws, uri, &text);
        }
        let config = AlConfig::default();

        native_pass_cache(&ws)
            .runs
            .store(0, std::sync::atomic::Ordering::Relaxed);
        for uri in &uris {
            syntax_diagnostics_at_root(&ws, uri, &config, None);
        }
        assert_eq!(pass_runs(&ws), 1);

        al_workspace::on_document_change(&ws, &uris[0], "codeunit 50100 C0 { }");
        for uri in &uris {
            syntax_diagnostics_at_root(&ws, uri, &config, None);
        }
        assert_eq!(pass_runs(&ws), 2, "an edit starts a new generation");
    }

    #[test]
    fn single_file_publish_skips_the_workspace_pass() {
        let ws = Workspace::new();
        let uris: Vec<Url> = ["A", "B"]
            .iter()
            .map(|name| Url::parse(&format!("file:///proj/{name}.al")).unwrap())
            .collect();
        for (index, uri) in uris.iter().enumerate() {
            let text = format!("codeunit {} C{index} {{ }}", 50100 + index);
            ws.documents.open(uri.clone(), text.clone()).unwrap();
            al_workspace::on_document_change(&ws, uri, &text);
        }
        let config = AlConfig::default();
        native_pass_cache(&ws)
            .runs
            .store(0, std::sync::atomic::Ordering::Relaxed);
        for edit in 0..3 {
            let text = format!("codeunit 50100 C0 {{ }} // {edit}");
            al_workspace::on_document_change(&ws, &uris[0], &text);
            syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
            syntax_diagnostics_fast_at_root(&ws, &uris[0], &config, None);
        }
        assert_eq!(pass_runs(&ws), 0);
    }

    #[test]
    fn native_lint_master_toggle_suppresses_workspace_rules() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Try.al"),
            r#"codeunit 50100 "Try"
{
    [TryFunction]
    procedure Write()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
    end;
}"#
            .to_string(),
        );
        let config = AlConfig {
            enable_native_lint: false,
            ..AlConfig::default()
        };
        assert!(native_workspace_diagnostics(&ws, &config).is_empty());
    }

    #[test]
    fn workspace_diagnostics_include_builtin_architecture_rules() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Customer.al"),
            r#"table 50100 "Customer Extension Data"
{
    fields
    {
        field(1; Name; Text[100])
        {
            DataClassification = CustomerContent;
        }
    }

    trigger OnInsert()
    begin
        Message('Inserted');
    end;
}"#
            .to_string(),
        );

        let diagnostics = native_workspace_diagnostics(&ws, &AlConfig::default());
        let architecture = diagnostics
            .iter()
            .find(|(_, diagnostic)| diagnostic.code == ARCHITECTURE_LAYER_VIOLATION)
            .expect("table UI coupling should surface as AL-NL009");
        assert!(
            architecture.1.message.contains("BUILTIN-TABLE-NO-DIALOG"),
            "diagnostic must retain the concrete architecture rule id: {:?}",
            architecture.1.message
        );
    }

    #[test]
    fn architecture_rule_respects_per_rule_toggle() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Customer.al"),
            r#"table 50100 "Customer Extension Data"
{
    trigger OnInsert()
    begin
        Message('Inserted');
    end;
}"#
            .to_string(),
        );
        let mut config = AlConfig::default();
        config
            .native_lint_rules
            .insert(ARCHITECTURE_LAYER_VIOLATION.to_string(), false);

        let diagnostics = native_workspace_diagnostics(&ws, &config);
        assert!(
            diagnostics
                .iter()
                .all(|(_, diagnostic)| diagnostic.code != ARCHITECTURE_LAYER_VIOLATION),
            "AL-NL009 should be suppressed by its per-rule toggle"
        );
    }

    #[test]
    fn malformed_architecture_config_is_an_error_not_empty_rules() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".alarch.json"), "{not json").unwrap();
        let ws = Workspace::new();

        let diagnostics =
            native_workspace_diagnostics_at_root(&ws, &AlConfig::default(), Some(root.path()));
        let (path, diagnostic) = diagnostics
            .iter()
            .find(|(_, diagnostic)| diagnostic.code == ARCHITECTURE_LAYER_VIOLATION)
            .expect("invalid architecture config must surface");
        assert!(path.ends_with(".alarch.json"));
        assert_eq!(diagnostic.severity, SyntaxDiagnosticSeverity::Error);
        assert!(diagnostic
            .message
            .contains("Invalid architecture configuration"));
    }

    #[test]
    fn native_lint_master_toggle_suppresses_file_local_catalogue_rules() {
        let src = r#"page 50100 "Item List"
{
    layout
    {
        area(Content)
        {
            field(Description; Rec.Description)
            {
            }
        }
    }
}"#;
        let (ws, uri) = make_workspace_with_text(src);
        let config = AlConfig {
            enable_native_lint: false,
            ..AlConfig::default()
        };
        let diagnostics = syntax_diagnostics(&ws, &uri, &config);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| !matches!(diagnostic.code.as_str(), "AL-NL006" | "AL-NL007")),
            "master toggle must suppress file-local native rules: {diagnostics:?}"
        );
    }

    #[test]
    fn native_lint_per_rule_toggle_suppresses_each_new_file_local_rule() {
        let cases = [
            (
                "AL-NL005",
                r#"codeunit 50100 Test
{
    procedure ReadItems()
    var
        Item: Record Item;
    begin
        Item.FindSet();
    end;
}"#,
            ),
            (
                "AL-NL006",
                r#"page 50100 "Item List"
{
    layout { area(Content) { field(Description; Rec.Description) { } } }
}"#,
            ),
            (
                "AL-NL007",
                r#"page 50100 "Item List"
{
    ApplicationArea = All;
    layout { area(Content) { field(Description; Rec.Description) { } } }
}"#,
            ),
        ];

        for (code, src) in cases {
            let (ws, uri) = make_workspace_with_text(src);
            let mut config = AlConfig::default();
            config.native_lint_rules.insert(code.to_string(), false);
            let diagnostics = syntax_diagnostics(&ws, &uri, &config);
            assert!(
                diagnostics.iter().all(|diagnostic| diagnostic.code != code),
                "{code} must honor its per-rule toggle: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn test_ts_range_to_query_range_converts_to_utf16() {
        let line = "// é好X";
        let source = line.as_bytes();
        let byte_col_x = line.find('X').unwrap();
        assert_eq!(byte_col_x, 8); // 2(//) + 1( ) + 2(é) + 3(好) = 8 bytes
        let ts_range = tree_sitter::Range {
            start_byte: byte_col_x,
            end_byte: byte_col_x + 1,
            start_point: tree_sitter::Point {
                row: 0,
                column: byte_col_x,
            },
            end_point: tree_sitter::Point {
                row: 0,
                column: byte_col_x + 1,
            },
        };
        let q = ts_range_to_query_range(ts_range, &al_syntax::SourceLines::new(source));
        assert_eq!(
            q.start.character, 5,
            "expected UTF-16 column 5 for 'X', got {} — looks like raw byte column",
            q.start.character
        );
        assert_eq!(q.end.character, 6, "end column should be 6 in UTF-16");
        assert_eq!(q.start.line, 0);
    }

    /// journey-02 and journey-03: the editor reports an unknown Record member
    /// and an undeclared name with the codes `alc` uses, from the workspace
    /// symbols and parse trees alone.
    #[test]
    fn native_diagnostics_report_al0118_and_al0132_without_the_bridge() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/test/src/Item.Table.al"),
            "table 50100 \"AZJ Item\"\n{\n    fields\n    {\n        field(1; Code; Code[20]) { }\n    }\n}\n".to_string(),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/test/src/C.Codeunit.al"),
            "codeunit 50101 C\n{\n    procedure P()\n    var\n        Item: Record \"AZJ Item\";\n    begin\n        Item.Code := 'A';\n        Item.NoSuchField := 'B';\n        Undeclared := 1;\n    end;\n}\n".to_string(),
        );
        let found: Vec<_> = native_workspace_diagnostics(&workspace, &AlConfig::default())
            .into_iter()
            .filter(|(_, d)| d.code == "AL0118" || d.code == "AL0132")
            .collect();
        assert_eq!(found.len(), 2, "{found:?}");
        let (path, member) = found.iter().find(|(_, d)| d.code == "AL0132").unwrap();
        assert!(path.ends_with("C.Codeunit.al"));
        assert_eq!(
            member.message,
            "'Record \"AZJ Item\"' does not contain a definition for 'NoSuchField'"
        );
        assert_eq!(member.source, "al-native");
        assert_eq!(member.severity, SyntaxDiagnosticSeverity::Error);
        assert_eq!(
            (member.range.start.line, member.range.start.character),
            (7, 13)
        );
        assert_eq!(member.range.end.character, 24);
        let (_, name) = found.iter().find(|(_, d)| d.code == "AL0118").unwrap();
        assert_eq!(
            name.message,
            "The name 'Undeclared' does not exist in the current context."
        );
    }

    /// `SyntaxDiagnostic` has no `PartialEq`, so lists compare by their debug
    /// form in a fixed order.
    fn sorted(mut diagnostics: Vec<SyntaxDiagnostic>) -> Vec<String> {
        diagnostics.sort_by(|a, b| {
            (
                a.range.start.line,
                a.range.start.character,
                &a.code,
                &a.message,
            )
                .cmp(&(
                    b.range.start.line,
                    b.range.start.character,
                    &b.code,
                    &b.message,
                ))
        });
        diagnostics
            .iter()
            .map(|diagnostic| format!("{diagnostic:?}"))
            .collect()
    }

    /// Each per-file run must report what the whole-project run reports for
    /// that file. The fast run leaves out only the transaction rules.
    fn assert_per_file_matches_project(ws: &Workspace, uris: &[Url]) {
        let config = AlConfig::default();
        // The single-file computation itself, uncached, against the
        // workspace-wide one. The calls below mostly read the pass cache.
        for transactions in [false, true] {
            let whole = native_workspace_diagnostics_impl(ws, &config, None, transactions, None);
            for uri in uris {
                let path = uri.to_file_path().unwrap();
                let single: Vec<SyntaxDiagnostic> =
                    native_workspace_diagnostics_impl(ws, &config, None, transactions, Some(&path))
                        .into_iter()
                        .filter(|(file, _)| file == &path)
                        .map(|(_, diagnostic)| diagnostic)
                        .collect();
                let expected: Vec<SyntaxDiagnostic> = whole
                    .iter()
                    .filter(|(file, _)| file == &path)
                    .map(|(_, diagnostic)| diagnostic.clone())
                    .collect();
                assert_eq!(
                    sorted(single),
                    sorted(expected),
                    "single-file native run of {uri}, transactions {transactions}"
                );
            }
        }
        let project = workspace_syntax_diagnostics_at_root(ws, &config, None).unwrap();
        for uri in uris {
            let path = uri.to_file_path().unwrap();
            let expected: Vec<SyntaxDiagnostic> = project
                .iter()
                .filter(|(file, _)| file == &path)
                .flat_map(|(_, diagnostics)| diagnostics.clone())
                .collect();
            let full = syntax_diagnostics_at_root(ws, uri, &config, None);
            assert_eq!(
                sorted(full),
                sorted(expected.clone()),
                "full per-file run of {uri}"
            );
            let fast = syntax_diagnostics_fast_at_root(ws, uri, &config, None);
            let expected_fast: Vec<SyntaxDiagnostic> = expected
                .into_iter()
                .filter(|diagnostic| {
                    diagnostic.code != super::super::transaction_lint::COMMIT_AFTER_DATABASE_CHANGE
                        && diagnostic.code
                            != super::super::transaction_lint::DATABASE_WRITE_IN_TRY_STACK
                })
                .collect();
            assert_eq!(
                sorted(fast),
                sorted(expected_fast),
                "fast per-file run of {uri}"
            );
        }
    }

    fn open_and_index(ws: &Workspace, uri: &Url, text: &str) {
        ws.documents
            .replace_or_open(uri.clone(), text.to_string())
            .unwrap();
        al_workspace::on_document_change(ws, uri, text);
    }

    #[test]
    fn per_file_native_lint_matches_project_run_before_and_after_a_cross_file_edit() {
        let ws = Workspace::new();
        let legacy = Url::parse("file:///proj/Legacy.al").unwrap();
        let buffer = Url::parse("file:///proj/Buffer.al").unwrap();
        let caller = Url::parse("file:///proj/Caller.al").unwrap();
        let legacy_obsolete = "codeunit 50100 Legacy\n{\n    [Obsolete('Use NewMethod', '25.0')]\n    procedure OldMethod()\n    begin\n    end;\n}\n";
        let legacy_active =
            "codeunit 50100 Legacy\n{\n    procedure OldMethod()\n    begin\n    end;\n}\n";
        let buffer_code = "table 50100 \"Item Buffer\"\n{\n    fields\n    {\n        field(1; \"Code\"; Code[20]) { }\n    }\n}\n";
        let buffer_key = "table 50100 \"Item Buffer\"\n{\n    fields\n    {\n        field(1; \"Key\"; Code[20]) { }\n    }\n}\n";
        let caller_text = "codeunit 50101 Caller\n{\n    trigger OnRun()\n    var\n        Buffer: Record \"Item Buffer\";\n    begin\n        OldMethod();\n        Buffer.\"Code\" := '';\n    end;\n}\n";
        open_and_index(&ws, &legacy, legacy_obsolete);
        open_and_index(&ws, &buffer, buffer_code);
        open_and_index(&ws, &caller, caller_text);
        let uris = [legacy.clone(), buffer.clone(), caller.clone()];
        let codes_of = |ws: &Workspace| -> Vec<String> {
            syntax_diagnostics_at_root(ws, &caller, &AlConfig::default(), None)
                .into_iter()
                .map(|diagnostic| diagnostic.code)
                .collect()
        };

        assert_per_file_matches_project(&ws, &uris);
        let before = codes_of(&ws);
        assert!(
            before
                .iter()
                .any(|code| code == super::super::obsolete_usage::OBSOLETE_USAGE),
            "the call to the obsolete procedure is reported: {before:?}"
        );
        assert!(!before.iter().any(|code| code == "AL0132"), "{before:?}");

        // Edits in the other two files change the caller's findings.
        open_and_index(&ws, &legacy, legacy_active);
        open_and_index(&ws, &buffer, buffer_key);
        assert_per_file_matches_project(&ws, &uris);
        let after = codes_of(&ws);
        assert!(
            !after
                .iter()
                .any(|code| code == super::super::obsolete_usage::OBSOLETE_USAGE),
            "{after:?}"
        );
        assert!(
            after.iter().any(|code| code == "AL0132"),
            "the renamed field is reported in the caller: {after:?}"
        );
    }

    /// One loaded package: table `Customer` and codeunit `Pkg Legacy` with an
    /// obsolete `Gone` and an obsolete `OldMethod`. AL-NC005 needs a package.
    fn add_test_package(ws: &Workspace) {
        let obsolete = |name: &str| al_symbols::MethodSymbol {
            name: name.to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: vec![al_symbols::AttributeSymbol {
                name: "Obsolete".to_string(),
                arguments: vec!["'Package gone'".to_string(), "'24.0'".to_string()],
            }],
            is_local: false,
            is_internal: false,
            is_protected: false,
        };
        ws.symbols.add_entries(&[
            al_symbols::model::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                package: "Base Application".to_string(),
                ..Default::default()
            },
            al_symbols::model::SymbolEntry {
                kind: al_symbols::ObjectKind::Codeunit,
                id: 70,
                name: "Pkg Legacy".to_string(),
                package: "Base Application".to_string(),
                methods: vec![obsolete("Gone"), obsolete("OldMethod")],
                ..Default::default()
            },
        ]);
    }

    fn codes_in(diagnostics: &[SyntaxDiagnostic]) -> Vec<String> {
        diagnostics.iter().map(|d| d.code.clone()).collect()
    }

    const BASE_FOO: &str =
        "table 50100 Foo\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n";
    const BASE_BAR: &str =
        "table 50100 Bar\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n";
    const FOO_EXT: &str = "tableextension 50101 FooExt extends Foo\n{\n}\n";

    /// A workspace with `Foo` and `FooExt`, the call graph built, and `Foo`
    /// then renamed to `Bar`.
    fn renamed_base_after_a_build() -> (Workspace, Url) {
        let ws = Workspace::new();
        add_test_package(&ws);
        let table = Url::parse("file:///proj/Foo.al").unwrap();
        let ext = Url::parse("file:///proj/FooExt.al").unwrap();
        open_and_index(&ws, &table, BASE_FOO);
        open_and_index(&ws, &ext, FOO_EXT);
        let config = AlConfig::default();
        let before = codes_in(&syntax_diagnostics_fast_at_root(&ws, &ext, &config, None));
        assert!(!before.iter().any(|code| code == "AL-NC005"), "{before:?}");
        drop(ws.get_or_build_call_graph().unwrap());
        open_and_index(&ws, &table, BASE_BAR);
        (ws, ext)
    }

    /// With the transaction rules off no pass builds the graph again, and
    /// the fast pass reports the extension of the renamed table.
    #[test]
    fn a_renamed_base_table_is_reported_on_its_extension_in_the_fast_pass() {
        let (ws, ext) = renamed_base_after_a_build();
        let mut config = AlConfig::default();
        for code in ["AL-NL003", "AL-NL004"] {
            config.native_lint_rules.insert(code.to_string(), false);
        }
        let codes = codes_in(&syntax_diagnostics_fast_at_root(&ws, &ext, &config, None));
        assert!(codes.iter().any(|code| code == "AL-NC005"), "{codes:?}");
    }

    /// The workspace pass computes the object checks before its own
    /// transaction step, which builds the graph again.
    #[test]
    fn a_renamed_base_table_is_reported_by_the_workspace_pass_before_its_transaction_step() {
        let (ws, ext) = renamed_base_after_a_build();
        let config = AlConfig::default();
        let path = ext.to_file_path().unwrap();
        let codes: Vec<String> = native_workspace_diagnostics_at_root(&ws, &config, None)
            .into_iter()
            .filter(|(file, _)| *file == path)
            .map(|(_, diagnostic)| diagnostic.code)
            .collect();
        assert!(codes.iter().any(|code| code == "AL-NC005"), "{codes:?}");
        let fast = codes_in(&syntax_diagnostics_fast_at_root(&ws, &ext, &config, None));
        assert!(fast.iter().any(|code| code == "AL-NC005"), "{fast:?}");
    }

    /// A base table whose file has a syntax error is still the target of its
    /// extension, before and after a call graph build.
    #[test]
    fn a_syntax_error_in_the_base_table_gives_no_dangling_extension() {
        let ws = Workspace::new();
        add_test_package(&ws);
        let table = Url::parse("file:///proj/Foo.al").unwrap();
        let ext = Url::parse("file:///proj/FooExt.al").unwrap();
        open_and_index(&ws, &table, BASE_FOO);
        open_and_index(&ws, &ext, FOO_EXT);
        let config = AlConfig::default();
        let broken = "table 50100 Foo\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n        field(2; \"Name\"; Text[\n    }\n}\n";
        for build in [false, true] {
            if build {
                open_and_index(&ws, &table, BASE_FOO);
                drop(ws.get_or_build_call_graph().unwrap());
            }
            open_and_index(&ws, &table, broken);
            let table_codes =
                codes_in(&syntax_diagnostics_fast_at_root(&ws, &table, &config, None));
            assert!(
                ws.file_index
                    .cached_parse_entry(&table.to_file_path().unwrap())
                    .unwrap()
                    .1
                    .root_node()
                    .has_error(),
                "the table text must not parse: {table_codes:?}"
            );
            let codes = codes_in(&syntax_diagnostics_fast_at_root(&ws, &ext, &config, None));
            assert!(
                !codes.iter().any(|code| code == "AL-NC005"),
                "build {build}: {codes:?}"
            );
        }
    }

    const LEGACY_OBSOLETE: &str = "codeunit 50100 Legacy\n{\n    [Obsolete('Use NewMethod', '25.0')]\n    procedure OldMethod()\n    begin\n    end;\n}\n";
    const LEGACY_ACTIVE: &str =
        "codeunit 50100 Legacy\n{\n    procedure OldMethod()\n    begin\n    end;\n}\n";
    const LEGACY_CALLER: &str = "codeunit 50102 Caller\n{\n    trigger OnRun()\n    var\n        L: Codeunit Legacy;\n    begin\n        L.OldMethod();\n    end;\n}\n";

    /// `[Obsolete]` removed from a workspace procedure after a call graph
    /// build: the call bound to it stops being reported, although a package
    /// procedure of the same name is still obsolete.
    #[test]
    fn an_obsolete_attribute_removed_after_a_build_leaves_the_caller() {
        let ws = Workspace::new();
        add_test_package(&ws);
        let legacy = Url::parse("file:///proj/Legacy.al").unwrap();
        let caller = Url::parse("file:///proj/Caller.al").unwrap();
        open_and_index(&ws, &legacy, LEGACY_OBSOLETE);
        open_and_index(&ws, &caller, LEGACY_CALLER);
        let config = AlConfig::default();
        let nl008 = |ws: &Workspace| {
            codes_in(&syntax_diagnostics_fast_at_root(ws, &caller, &config, None))
                .into_iter()
                .filter(|code| code == super::super::obsolete_usage::OBSOLETE_USAGE)
                .count()
        };
        drop(ws.get_or_build_call_graph().unwrap());
        assert_eq!(nl008(&ws), 1);
        open_and_index(&ws, &legacy, LEGACY_ACTIVE);
        assert_eq!(nl008(&ws), 0);
        // And back: added after the build, the call is reported again.
        drop(ws.get_or_build_call_graph().unwrap());
        open_and_index(&ws, &legacy, LEGACY_OBSOLETE);
        assert_eq!(nl008(&ws), 1);
    }

    /// A syntax error in the file of the active overload keeps its
    /// declaration, so the unqualified call is not reported.
    #[test]
    fn a_syntax_error_in_the_active_overload_file_gives_no_new_obsolete_call() {
        let ws = Workspace::new();
        add_test_package(&ws);
        let first = Url::parse("file:///proj/A.al").unwrap();
        let second = Url::parse("file:///proj/B.al").unwrap();
        let caller = Url::parse("file:///proj/Caller.al").unwrap();
        open_and_index(&ws, &first, "codeunit 50100 A\n{\n    [Obsolete('Gone', '25.0')]\n    procedure Shared()\n    begin\n    end;\n}\n");
        let active = "codeunit 50101 B\n{\n    procedure Shared()\n    begin\n    end;\n\n    procedure Other()\n    begin\n    end;\n}\n";
        let broken = "codeunit 50101 B\n{\n    procedure Shared()\n    begin\n    end;\n\n    procedure Other()\n    var\n        Value: Integer;\n    begin\n        Value := ;\n    end;\n}\n";
        open_and_index(&ws, &second, active);
        open_and_index(&ws, &caller, "codeunit 50102 Caller\n{\n    trigger OnRun()\n    begin\n        Shared();\n    end;\n}\n");
        let config = AlConfig::default();
        let nl008 = |ws: &Workspace| {
            codes_in(&syntax_diagnostics_fast_at_root(ws, &caller, &config, None))
                .into_iter()
                .filter(|code| code == super::super::obsolete_usage::OBSOLETE_USAGE)
                .count()
        };
        assert_eq!(nl008(&ws), 0);
        for build in [false, true] {
            if build {
                open_and_index(&ws, &second, active);
                drop(ws.get_or_build_call_graph().unwrap());
            }
            open_and_index(&ws, &second, broken);
            assert_eq!(nl008(&ws), 0, "build {build}");
        }
    }

    /// Package objects are still targets and package `[Obsolete]`
    /// procedures still warn, before and after a call graph build.
    #[test]
    fn package_targets_and_package_obsolete_procedures_still_count() {
        let ws = Workspace::new();
        add_test_package(&ws);
        let ext = Url::parse("file:///proj/CustExt.al").unwrap();
        let missing = Url::parse("file:///proj/MissingExt.al").unwrap();
        let caller = Url::parse("file:///proj/Caller.al").unwrap();
        open_and_index(
            &ws,
            &ext,
            "tableextension 50101 CustExt extends Customer\n{\n}\n",
        );
        open_and_index(
            &ws,
            &missing,
            "tableextension 50103 MissingExt extends Nowhere\n{\n}\n",
        );
        open_and_index(&ws, &caller, "codeunit 50102 Caller\n{\n    trigger OnRun()\n    var\n        P: Codeunit \"Pkg Legacy\";\n    begin\n        P.Gone();\n    end;\n}\n");
        let config = AlConfig::default();
        for build in [false, true] {
            if build {
                drop(ws.get_or_build_call_graph().unwrap());
            }
            let codes =
                |uri: &Url| codes_in(&syntax_diagnostics_fast_at_root(&ws, uri, &config, None));
            assert!(
                !codes(&ext).iter().any(|code| code == "AL-NC005"),
                "build {build}"
            );
            assert!(
                codes(&missing).iter().any(|code| code == "AL-NC005"),
                "build {build}"
            );
            assert!(
                codes(&caller)
                    .iter()
                    .any(|code| code == super::super::obsolete_usage::OBSOLETE_USAGE),
                "build {build}"
            );
        }
    }

    /// A re-index does not wait for the facts walk: the walk is held inside
    /// the extraction of one file while another thread indexes that file.
    #[test]
    fn a_reindex_does_not_wait_for_the_facts_walk() {
        use std::sync::{mpsc, Arc, Barrier};
        let ws = Workspace::new();
        let held = std::path::PathBuf::from("/facts-walk-hold/Held.al");
        for index in 0..20 {
            ws.file_index.add_file(
                std::path::PathBuf::from(format!("/facts-walk-hold/F{index}.al")),
                format!("codeunit {} C{index} {{ }}", 50000 + index),
            );
        }
        ws.file_index
            .add_file(held.clone(), "codeunit 50100 Held { }".to_string());
        let (reached, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        super::super::native_facts::hold::set(held.clone(), reached.clone(), release.clone());
        std::thread::scope(|scope| {
            let walk = scope.spawn(|| super::super::native_facts::facts(&ws).files.len());
            reached.wait();
            let (done, finished) = mpsc::channel();
            let writer = {
                let (ws, held) = (&ws, held.clone());
                scope.spawn(move || {
                    ws.file_index.add_file(
                        held,
                        "codeunit 50100 Held { procedure P() begin end; }".to_string(),
                    );
                    done.send(()).unwrap();
                })
            };
            let wrote = finished
                .recv_timeout(std::time::Duration::from_secs(60))
                .is_ok();
            release.wait();
            writer.join().unwrap();
            assert!(wrote, "the re-index waited for the facts walk");
            // The held file was re-indexed during its extraction, so the
            // walk leaves its facts to the next pass.
            assert_eq!(walk.join().unwrap(), 20);
        });
        let facts = super::super::native_facts::facts(&ws);
        assert_eq!(facts.files.len(), 21);
        assert_eq!(facts.files[&held].procedure_names, ["p"]);
    }

    /// Facts stored while a file had no object row bind its table once the
    /// row is there.
    #[test]
    fn facts_stored_before_the_object_row_bind_the_table_once_it_is_added() {
        let ws = Workspace::new();
        let table = std::path::PathBuf::from("/proj/Buffer.al");
        let caller = std::path::PathBuf::from("/proj/Caller.al");
        ws.file_index.add_file(
            table.clone(),
            "table 50100 Buffer\n{\n    fields\n    {\n        field(1; \"Code\"; Code[20]) { }\n    }\n}\n".to_string(),
        );
        ws.file_index.add_file(
            caller.clone(),
            "codeunit 50101 Caller\n{\n    trigger OnRun()\n    var\n        Buffer: Record Buffer;\n    begin\n        Buffer.\"Missing\" := '';\n    end;\n}\n".to_string(),
        );
        let (_, row) = ws.file_index.object_infos.remove(&table).unwrap();
        drop(super::super::native_facts::facts(&ws));
        ws.file_index.object_infos.insert(table.clone(), row);
        let codes: Vec<String> = native_workspace_diagnostics_impl(
            &ws,
            &AlConfig::default(),
            None,
            false,
            Some(&caller),
        )
        .into_iter()
        .map(|(_, diagnostic)| diagnostic.code)
        .collect();
        assert!(codes.iter().any(|code| code == "AL0132"), "{codes:?}");
        assert!(!codes.iter().any(|code| code == "AL0118"), "{codes:?}");
    }

    /// The architecture end column reads a line from the table as
    /// `str::lines` gives it.
    #[test]
    fn indexed_line_matches_str_lines() {
        for text in [
            "",
            "a",
            "a\n",
            "\n",
            "a\r\nb",
            "x\r\n\r\n",
            "a\rb\n",
            "a\r",
            "é\nz",
        ] {
            let lines = al_syntax::SourceLines::new(text.as_bytes());
            for row in 0..4 {
                assert_eq!(
                    indexed_line(&lines, row),
                    text.lines().nth(row),
                    "{text:?} {row}"
                );
            }
        }
    }

    /// The ranges of many native findings in one file come from one line
    /// table of that file.
    #[test]
    fn native_findings_in_one_file_share_one_line_table() {
        let ws = Workspace::new();
        add_test_package(&ws);
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Dup.al"),
            "table 50100 A\n{\n    fields\n    {\n        field(1; F1; Integer) { }\n        field(1; F2; Integer) { }\n        field(1; F3; Integer) { }\n    }\n}\n\ntable 50100 B\n{\n}\n".to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/Other.al"),
            "codeunit 50101 C\n{\n}\n\ncodeunit 50101 D\n{\n}\n".to_string(),
        );
        let before = line_tables_built();
        let native: Vec<_> =
            native_workspace_diagnostics_impl(&ws, &AlConfig::default(), None, false, None)
                .into_iter()
                .filter(|(_, diagnostic)| diagnostic.code.starts_with("AL-NC"))
                .collect();
        let built = line_tables_built() - before;
        let files: std::collections::HashSet<_> = native.iter().map(|(path, _)| path).collect();
        assert!(native.len() > files.len(), "{native:?}");
        assert_eq!(built, files.len(), "{native:?}");
    }

    thread_local! {
        static LINE_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Note one line table built for finding ranges on this thread.
    pub(super) fn count_line_table() {
        LINE_TABLES.with(|count| count.set(count.get() + 1));
    }

    fn line_tables_built() -> usize {
        LINE_TABLES.with(std::cell::Cell::get)
    }

    thread_local! {
        static ANCHOR_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static CONFIGURATION_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Note one walk of the file index for the anchor path on this thread.
    pub(super) fn count_anchor_walk() {
        ANCHOR_WALKS.with(|count| count.set(count.get() + 1));
    }

    /// Note one read of a configuration file for a finding range on this
    /// thread.
    pub(super) fn count_configuration_read() {
        CONFIGURATION_READS.with(|count| count.set(count.get() + 1));
    }

    /// The anchor path walked every indexed file and a configuration file was
    /// read from disk once per finding. One pass now does each once.
    #[test]
    fn a_pass_walks_for_the_anchor_and_reads_each_configuration_file_once() {
        let ws = Workspace::new();
        for i in 0..200 {
            ws.file_index.add_file(
                std::path::PathBuf::from(format!("/proj/F{i:03}.al")),
                format!("codeunit {} F{i:03} {{ }}", 50000 + i),
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.json");
        std::fs::write(&app, "{ \"id\": 1 }\n}").unwrap();
        let places = FindingPlaces::new(&ws, None);
        let walks = ANCHOR_WALKS.with(std::cell::Cell::get);
        let reads = CONFIGURATION_READS.with(std::cell::Cell::get);
        let anchors: Vec<_> = (0..4).map(|_| places.anchor()).collect();
        let ranges: Vec<_> = (0..4).map(|_| places.configuration_range(&app)).collect();
        assert_eq!(ANCHOR_WALKS.with(std::cell::Cell::get) - walks, 1);
        assert_eq!(CONFIGURATION_READS.with(std::cell::Cell::get) - reads, 1);
        assert!(anchors
            .iter()
            .all(|anchor| anchor == std::path::Path::new("/proj/F000.al")));
        let first_line = crate::queries::Range {
            start: crate::queries::Position {
                line: 0,
                character: 0,
            },
            end: crate::queries::Position {
                line: 0,
                character: 11,
            },
        };
        assert!(
            ranges.iter().all(|range| range == &Ok(first_line)),
            "{ranges:?}"
        );
    }

    thread_local! {
        static EXTRACTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(in crate::queries) fn note_extracted() {
        EXTRACTED.with(|count| count.set(count.get() + 1));
    }

    fn extracted() -> usize {
        EXTRACTED.with(std::cell::Cell::get)
    }

    /// The work of the fast pass after one edit follows the edited file. A
    /// workspace of 200 files, every tenth with a syntax error, one open.
    #[test]
    fn a_body_edit_in_a_large_workspace_reads_only_the_edited_file() {
        let ws = Workspace::new();
        for index in 1..200 {
            let path = std::path::PathBuf::from(format!("/proj/F{index:03}.al"));
            let text = if index % 10 == 0 {
                format!(
                    "codeunit {} C{index}\n{{\n    procedure P(\n    begin\n    end;\n}}\n",
                    50000 + index
                )
            } else {
                format!(
                    "table {id} T{index}\n{{\n    fields\n    {{\n        field(1; \"No.\"; Code[20]) {{ }}\n    }}\n}}\n\ncodeunit {id} C{index}\n{{\n    [Obsolete('Gone', '25.0')]\n    procedure Old{index}()\n    begin\n    end;\n}}\n",
                    id = 50000 + index
                )
            };
            ws.file_index.add_file(path, text);
        }
        let edited = Url::parse("file:///proj/F000.al").unwrap();
        let body = |statement: &str| {
            format!(
                "codeunit 50000 C0\n{{\n    trigger OnRun()\n    var\n        Item: Record T1;\n    begin\n        Old1();\n        Item.\"No.\" := '';\n{statement}    end;\n}}\n"
            )
        };
        open_and_index(&ws, &edited, &body(""));
        let config = AlConfig::default();
        let warm = syntax_diagnostics_fast_at_root(&ws, &edited, &config, None);
        assert!(
            warm.iter()
                .any(|diagnostic| diagnostic.code == super::super::obsolete_usage::OBSOLETE_USAGE),
            "{warm:?}"
        );

        open_and_index(&ws, &edited, &body("        Old2();\n"));
        let copies = ws.file_index.text_copies();
        let parses = al_syntax::parser::parses_on_this_thread();
        let extractions = extracted();
        let computed = super::super::native_facts::files_computed(&ws);
        let after = syntax_diagnostics_fast_at_root(&ws, &edited, &config, None);
        let copies = ws.file_index.text_copies() - copies;
        let parses = al_syntax::parser::parses_on_this_thread() - parses;
        let extractions = extracted() - extractions;
        let computed = super::super::native_facts::files_computed(&ws) - computed;
        eprintln!(
            "fast pass after one edit: copies {copies}, parses {parses}, extracted {extractions}, facts computed {computed}"
        );
        assert_eq!(
            after
                .iter()
                .filter(|diagnostic| diagnostic.code == super::super::obsolete_usage::OBSOLETE_USAGE)
                .count(),
            2,
            "{after:?}"
        );
        assert_eq!(copies, 0, "texts copied");
        assert_eq!(parses, 0, "files parsed");
        assert!(extractions <= 1, "files extracted: {extractions}");
        assert_eq!(computed, 1, "files whose facts were computed");
    }

    fn write_aged(path: &std::path::Path, text: &str, age_secs: u64) {
        std::fs::write(path, text).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs))
            .unwrap();
    }

    fn codes_for(
        ws: &Workspace,
        root: &std::path::Path,
        path: &std::path::Path,
        only: bool,
    ) -> Vec<String> {
        native_workspace_diagnostics_impl(
            ws,
            &AlConfig::default(),
            Some(root),
            false,
            only.then_some(path),
        )
        .into_iter()
        .filter(|(file, _)| file == path)
        .map(|(_, diagnostic)| diagnostic.code)
        .collect()
    }

    /// A finding that depends on another file or on a configuration file
    /// follows a change there, in the fast pass and in the workspace pass.
    #[test]
    fn a_finding_from_another_file_follows_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_aged(
            &root.join("app.json"),
            r#"{"idRanges":[{"from":50000,"to":50999}]}"#,
            3600,
        );
        write_aged(
            &root.join("AppSourceCop.json"),
            r#"{"mandatoryAffixes":["ABC"]}"#,
            3600,
        );
        let a = root.join("A.al");
        let b = root.join("B.al");
        let uri_a = Url::from_file_path(&a).unwrap();
        let uri_b = Url::from_file_path(&b).unwrap();
        let ws = Workspace::new();
        open_and_index(&ws, &uri_a, "codeunit 50100 \"ABC A\" { }");
        open_and_index(&ws, &uri_b, "codeunit 50100 \"ABC B\" { }");

        for only in [true, false] {
            let codes = codes_for(&ws, root, &a, only);
            assert!(
                codes.iter().any(|code| code == "AL-NC001"),
                "{only}: {codes:?}"
            );
            assert!(
                !codes.iter().any(|code| code == "AL-NC004"),
                "{only}: {codes:?}"
            );
        }
        let fast = syntax_diagnostics_fast_at_root(&ws, &uri_a, &AlConfig::default(), Some(root));
        assert!(
            fast.iter().any(|diagnostic| diagnostic.code == "AL-NC001"),
            "{fast:?}"
        );

        // The other file takes a free ID.
        open_and_index(&ws, &uri_b, "codeunit 50101 \"ABC B\" { }");
        for only in [true, false] {
            let codes = codes_for(&ws, root, &a, only);
            assert!(
                !codes.iter().any(|code| code == "AL-NC001"),
                "{only}: {codes:?}"
            );
        }
        let fast = syntax_diagnostics_fast_at_root(&ws, &uri_a, &AlConfig::default(), Some(root));
        assert!(
            !fast.iter().any(|diagnostic| diagnostic.code == "AL-NC001"),
            "{fast:?}"
        );

        // The affix rules change to one the name lacks, then back.
        write_aged(
            &root.join("AppSourceCop.json"),
            r#"{"mandatoryAffixes":["XYZW"]}"#,
            1800,
        );
        for only in [true, false] {
            let codes = codes_for(&ws, root, &a, only);
            assert!(
                codes.iter().any(|code| code == "AL-NC004"),
                "{only}: {codes:?}"
            );
        }
        write_aged(
            &root.join("AppSourceCop.json"),
            r#"{"mandatoryAffixes":["ABC"]}"#,
            900,
        );
        for only in [true, false] {
            let codes = codes_for(&ws, root, &a, only);
            assert!(
                !codes.iter().any(|code| code == "AL-NC004"),
                "{only}: {codes:?}"
            );
        }
    }

    fn native_of_every_file(ws: &Workspace, paths: &[std::path::PathBuf]) -> Vec<String> {
        let config = AlConfig::default();
        let mut out = vec![format!(
            "{:?}",
            native_workspace_diagnostics_impl(ws, &config, None, false, None)
        )];
        for path in paths {
            out.push(format!(
                "{:?}",
                native_workspace_diagnostics_impl(ws, &config, None, false, Some(path))
            ));
        }
        out
    }

    /// After a run of edits, the native findings read from the kept facts are
    /// the ones a new workspace with the same files reports.
    #[test]
    fn kept_facts_give_the_findings_of_a_fresh_workspace() {
        let table = |field: &str| {
            format!("table 50100 Buffer\n{{\n    fields\n    {{\n        field(1; \"{field}\"; Code[20]) {{ }}\n    }}\n}}\n")
        };
        let legacy = "codeunit 50101 Legacy\n{\n    [Obsolete('Gone', '25.0')]\n    procedure OldMethod()\n    begin\n    end;\n}\n";
        let caller = |statement: &str| {
            format!("codeunit 50102 Caller\n{{\n    trigger OnRun()\n    var\n        Buffer: Record Buffer;\n    begin\n        OldMethod();\n        Buffer.\"Code\" := '';\n{statement}    end;\n}}\n")
        };
        let spare = "codeunit 50101 Spare { }";
        let uri = |name: &str| Url::parse(&format!("file:///proj/{name}.al")).unwrap();
        let ws = Workspace::new();
        open_and_index(&ws, &uri("Buffer"), &table("Code"));
        open_and_index(&ws, &uri("Legacy"), legacy);
        open_and_index(&ws, &uri("Caller"), &caller(""));
        open_and_index(&ws, &uri("Spare"), spare);
        let paths: Vec<_> = ["Buffer", "Legacy", "Caller", "Spare"]
            .iter()
            .map(|name| uri(name).to_file_path().unwrap())
            .collect();
        let _ = native_of_every_file(&ws, &paths);

        // A body edit, a syntax error added and fixed, a renamed field and a
        // removed file.
        open_and_index(&ws, &uri("Caller"), &caller("        OldMethod();\n"));
        let _ = native_of_every_file(&ws, &paths);
        open_and_index(
            &ws,
            &uri("Legacy"),
            "codeunit 50101 Legacy\n{\n    procedure OldMethod(\n}\n",
        );
        let _ = native_of_every_file(&ws, &paths);
        open_and_index(&ws, &uri("Legacy"), legacy);
        open_and_index(&ws, &uri("Buffer"), &table("Key"));
        let _ = native_of_every_file(&ws, &paths);
        ws.file_index.remove_file(&paths[3]);
        let kept = native_of_every_file(&ws, &paths);

        let fresh = Workspace::new();
        open_and_index(&fresh, &uri("Buffer"), &table("Key"));
        open_and_index(&fresh, &uri("Legacy"), legacy);
        open_and_index(&fresh, &uri("Caller"), &caller("        OldMethod();\n"));
        assert_eq!(kept, native_of_every_file(&fresh, &paths));
        assert!(kept[0].contains("AL0132"), "{}", kept[0]);
        assert!(
            kept[0].contains(super::super::obsolete_usage::OBSOLETE_USAGE),
            "{}",
            kept[0]
        );
    }

    /// A project pass that skips the transaction rules does not build the
    /// dependency source index. The pass that includes them builds it and
    /// adds their findings to the same lists.
    #[test]
    fn a_project_pass_without_transaction_rules_leaves_the_dependency_index_unbuilt() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/Committer.al").unwrap();
        open_and_index(
            &ws,
            &uri,
            "codeunit 50140 Committer\n{\n    procedure Run()\n    var\n        Customer: Record Customer;\n    begin\n        Customer.Modify();\n        Commit();\n    end;\n}\n",
        );
        let config = AlConfig::default();
        let codes = |found: &[(std::path::PathBuf, Vec<SyntaxDiagnostic>)]| {
            let mut codes: Vec<String> = found
                .iter()
                .flat_map(|(_, list)| list.iter().map(|d| d.code.clone()))
                .collect();
            codes.sort();
            codes
        };

        assert!(transaction_rules_wait_for_index(&ws, &config));
        let skipped = workspace_syntax_diagnostics_of(
            &ws,
            project_snapshot(&ws).unwrap(),
            &config,
            None,
            TransactionRules::Skip,
        )
        .unwrap();
        assert!(!ws.dependency_source_index_is_ready());
        let skipped = codes(&skipped);
        assert!(
            !skipped.iter().any(|code| code == "AL-NL003"),
            "{skipped:?}"
        );

        let full = workspace_syntax_diagnostics_of(
            &ws,
            project_snapshot(&ws).unwrap(),
            &config,
            None,
            TransactionRules::Include,
        )
        .unwrap();
        assert!(ws.dependency_source_index_is_ready());
        assert!(!transaction_rules_wait_for_index(&ws, &config));
        assert_eq!(pass_runs(&ws), 1, "the full pass reuses the first walk");
        let mut expected = skipped.clone();
        expected.push("AL-NL003".to_string());
        expected.sort();
        assert_eq!(codes(&full), expected);
    }

    /// The workspace pass, transaction rules included, reads the parse
    /// entries in place and copies no file text, after an edit as on the
    /// first run.
    #[test]
    fn the_workspace_pass_copies_no_file_text() {
        let ws = Workspace::new();
        let uri = |index: usize| Url::parse(&format!("file:///proj/F{index:02}.al")).unwrap();
        let text = |index: usize, statement: &str| {
            format!(
                "codeunit {} C{index}\n{{\n    procedure P{index}()\n    var\n        Customer: Record Customer;\n    begin\n        Customer.Modify();\n{statement}    end;\n}}\n",
                50000 + index
            )
        };
        for index in 0..20 {
            open_and_index(&ws, &uri(index), &text(index, ""));
        }
        let config = AlConfig::default();
        let copies = ws.file_index.text_copies();
        drop(native_workspace_diagnostics_impl(
            &ws, &config, None, true, None,
        ));
        let first = ws.file_index.text_copies() - copies;
        open_and_index(&ws, &uri(3), &text(3, "        Commit();\n"));
        let copies = ws.file_index.text_copies();
        let after = native_workspace_diagnostics_impl(&ws, &config, None, true, None);
        let edited = ws.file_index.text_copies() - copies;
        eprintln!("workspace pass texts copied: first {first}, after an edit {edited}");
        assert!(
            after.iter().any(|(_, diagnostic)| diagnostic.code
                == super::super::transaction_lint::COMMIT_AFTER_DATABASE_CHANGE),
            "{after:?}"
        );
        assert_eq!(
            (first, edited),
            (0, 0),
            "texts copied by the workspace pass"
        );
    }
}
