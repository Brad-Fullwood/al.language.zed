//! Symbol-aware transaction lint for AL workspaces.
//!
//! These rules deliberately live in `al-analysis`, not `al-syntax`: deciding
//! whether a write or `Commit()` is dangerous requires the resolved procedure,
//! event, trigger, interface, and dependency graph. A file-local token scan
//! cannot see the transaction stack that gives either operation its meaning.

use crate::resolution::calls::{parameter_counts, CallSyntax};
use al_syntax::IdentifierText;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use al_insight::calls::{EffectSite, ProcedureEffectSites, SourceRange};
use al_insight::graph::{InsightGraph, NodeKey};
use al_insight::index::{CallGraph, EdgeKind, NodeId};
use al_symbols::ObjectKind;
use al_workspace::Workspace;

use super::Range;

/// A `Commit()` reachable after an earlier database mutation in the same
/// transaction stack. The commit prevents a caller from rolling that mutation
/// back.
pub const COMMIT_AFTER_DATABASE_CHANGE: &str = "AL-NL003";
/// A database mutation made directly or transitively from a `[TryFunction]`.
/// AL does not roll these writes back when the try function returns `false`.
pub const DATABASE_WRITE_IN_TRY_STACK: &str = "AL-NL004";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceLintSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLintDiagnostic {
    pub code: &'static str,
    pub message: String,
    pub file: PathBuf,
    /// LSP-ready range (0-based lines, UTF-16 columns).
    pub range: Range,
    pub severity: WorkspaceLintSeverity,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkspaceLintRuleInfo {
    pub code: &'static str,
    pub name: &'static str,
    pub severity: WorkspaceLintSeverity,
    pub description: &'static str,
}

const RULES: &[WorkspaceLintRuleInfo] = &[
    WorkspaceLintRuleInfo {
        code: COMMIT_AFTER_DATABASE_CHANGE,
        name: "commit-after-database-change",
        severity: WorkspaceLintSeverity::Warning,
        description: "Commit() is reachable after a database change in the same resolved call/event stack and can prevent caller rollback.",
    },
    WorkspaceLintRuleInfo {
        code: DATABASE_WRITE_IN_TRY_STACK,
        name: "database-write-in-try-stack",
        severity: WorkspaceLintSeverity::Warning,
        description: "A database write is directly or transitively reachable from a [TryFunction] and is not rolled back when the try call fails.",
    },
];

#[must_use]
pub fn transaction_lint_rules() -> &'static [WorkspaceLintRuleInfo] {
    RULES
}

/// Effects resolved to a callable node. The live pass borrows the paths and
/// sites from the per-file cache and the dependency summaries.
#[derive(Debug, Clone)]
struct ProcedureEffects<'a> {
    node: NodeId,
    ambiguous_caller: bool,
    ignored_commit_edge: Option<NodeId>,
    file: Cow<'a, Path>,
    declaration_range: Range,
    reportable: bool,
    is_try_function: bool,
    writes: Cow<'a, [EffectSite]>,
    commits: Cow<'a, [EffectSite]>,
    /// Dependency/workspace event named by `[EventSubscriber]`, when present.
    subscriber_target: Option<(String, String)>,
}

/// Run transaction lint across the fully-resolved workspace call/event graph.
///
/// Resolution includes workspace calls, interface dispatch, codeunit-run
/// dispatch, record triggers, event subscribers, and object/method declarations
/// loaded from standard and third-party `.app` packages. When a package embeds
/// AL source, its complete procedure bodies participate in call/effect
/// resolution. Symbol-only packages retain declaration/event fallback behavior.
///
/// The findings are kept per workspace generation. The per-file refresh after
/// a typing pause and the project republish that follows ask for the same
/// generation, and so does each file opened at start-up.
pub fn transaction_lints(
    workspace: &Workspace,
) -> Result<Vec<WorkspaceLintDiagnostic>, al_workspace::CallGraphBuildError> {
    workspace
        .cached_project_pass("transaction_lints", || compute_transaction_lints(workspace))
        .map(|findings| findings.as_ref().clone())
}

fn compute_transaction_lints(
    workspace: &Workspace,
) -> Result<Vec<WorkspaceLintDiagnostic>, al_workspace::CallGraphBuildError> {
    // A finding must be anchored at a project Commit, write, or TryFunction.
    // Dependencies can supply the other end of the path, never both ends.
    // Read the same parsed sites used below before asking for a graph: a
    // declaration edit may invalidate every node in the dependency graph.
    let stop = al_project::cancel::cancelled;
    let files = workspace.indexed_files()?;
    let cache = super::diagnostics::native_pass_cache(workspace);
    let sites = super::pass_rows::per_file(&cache.effects, (), &files, |file| {
        if stop() {
            return Err(al_insight::calls::SourceGraphError::Cancelled);
        }
        super::pass_rows::note(workspace, super::pass_rows::Work::Effects, 1);
        file_sites(file)
    })?;
    if stop() {
        return Err(al_insight::calls::SourceGraphError::Cancelled.into());
    }
    if !sites
        .iter()
        .flat_map(|file| file.iter())
        .flat_map(|object| &object.procedures)
        .any(|procedure| is_diagnostic_anchor(&procedure.sites))
    {
        return Ok(Vec::new());
    }

    // Ensure the cached graph is workspace-enriched (package nodes alone are
    // insufficient), then build a private fully-resolved edge set. The shared
    // interactive graph resolves only high-fanout files eagerly and also links
    // interface declarations to their implementers, so its edges are not the
    // ones this pass walks. Its node table is the one this pass needs: both
    // are built from `insight`, so the private graph shares it.
    let (insight, cached_call_graph) = workspace.get_or_build_call_graph()?;
    let mut call_graph = match cached_call_graph.as_ref() {
        Some(cached) => cached.with_shared_nodes(&insight),
        None => CallGraph::build_from_insight(&insight),
    };
    drop(cached_call_graph);
    // The call rows of the last build on this insight graph serve the
    // files not edited since.
    // The pass stops between files and between objects once the request
    // is cancelled. `cached_project_pass` keeps no error, so a request that
    // waited on this one runs the pass itself. The graph build above runs to
    // the end, as other requests read its result.
    let rows = workspace.workspace_call_rows_until(&insight, &stop)?;
    al_insight::calls::resolve_all_call_edges_from_rows_until(
        rows.iter().flat_map(|file| file.iter()),
        &mut call_graph,
        &stop,
    )?;
    drop(rows);
    // Replays the dependency summary edges of the last pass on the same
    // insight graph when the nodes they read are unchanged.
    workspace.resolve_all_summary_call_edges_reusing(&insight, &mut call_graph)?;
    let dependency_sources = workspace.get_or_build_dependency_source_index()?;
    let dependency_files = dependency_sources.files();

    // Rebind the sites against the current node identities. Intermediate
    // callers without effects still participate through the graph's edges.
    let mut local = Vec::new();
    for (file, objects) in files.iter().zip(&sites) {
        if stop() {
            return Err(al_insight::calls::SourceGraphError::Cancelled.into());
        }
        for object in objects.iter() {
            for procedure in &object.procedures {
                local.extend(procedure_effects(
                    Cow::Borrowed(&file.path),
                    &object.name,
                    object.kind,
                    Cow::Borrowed(&procedure.sites),
                    procedure.calls,
                    &insight,
                    true,
                ));
            }
        }
    }
    let summary_effects = collect_summary_effects(&dependency_files, &insight, false)?;
    let effects: Vec<_> = local.iter().chain(&summary_effects).collect();
    Ok(lint_effects(&effects, &call_graph))
}

/// Parsed sites are independent of the callable node table. Only the parse
/// and object entries of this file can change them.
pub(super) struct ObjectSites {
    name: String,
    kind: ObjectKind,
    procedures: Vec<LocalSites>,
}

struct LocalSites {
    sites: ProcedureEffectSites,
    calls: CallEvidence,
}

#[derive(Clone, Copy, Default)]
struct CallEvidence {
    ambiguous_caller: bool,
    ignore_local_commit: bool,
}

fn is_try_function(sites: &ProcedureEffectSites) -> bool {
    sites
        .attributes
        .iter()
        .any(|(attr, _)| attr.eq_ignore_ascii_case("TryFunction"))
}

fn is_diagnostic_anchor(sites: &ProcedureEffectSites) -> bool {
    !sites.writes.is_empty() || !sites.commits.is_empty() || is_try_function(sites)
}

/// Object-local overloads shared by the graph pass and the editor's validation
/// of previously reported sites. Parameter lookup skips procedure bodies.
#[derive(Default)]
pub struct CommitOverloads(Vec<Option<std::ops::RangeInclusive<usize>>>);

impl CommitOverloads {
    pub fn in_object(scope: tree_sitter::Node<'_>, source: &str) -> Self {
        let mut local_arities = Vec::new();
        super::definition::visit_procedure_headers(scope, |decl, name| {
            if al_syntax::node_text_clean(name, source.as_bytes())
                .is_some_and(|n| n.is_identifier("Commit"))
            {
                local_arities.push(parameter_counts(decl));
            }
        });
        Self(local_arities)
    }

    /// Keep only built-in calls. Return whether to ignore the graph's
    /// name-only edge to a local Commit declaration for this procedure.
    pub fn retain_builtin(
        &self,
        scope: tree_sitter::Node<'_>,
        sites: &mut ProcedureEffectSites,
    ) -> bool {
        let local_arities = &self.0;
        let shadowed = local_arities
            .iter()
            .any(|arity| arity.as_ref().is_none_or(|range| range.contains(&0)));
        let mut ignore_local_commit = false;
        if !sites.commits.is_empty() {
            let mut commits = std::mem::take(&mut sites.commits).into_vec();
            // Bare calls add a name-only edge to the object's Commit procedure.
            // Keep it only if a call in this body fits the local declaration.
            ignore_local_commit = !local_arities.is_empty();
            commits.retain(|site| {
                let Some(CallSyntax::Explicit(Some(count))) = scope
                    .descendant_for_byte_range(site.byte_start, site.byte_start + 1)
                    .map(CallSyntax::at)
                else {
                    return false;
                };
                if local_arities
                    .iter()
                    .flatten()
                    .any(|range| range.contains(&count))
                {
                    ignore_local_commit = false;
                }
                count == 0 && !shadowed
            });
            sites.commits = commits.into_boxed_slice();
        }
        ignore_local_commit
    }
}

fn object_sites(
    scope: tree_sitter::Node<'_>,
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<LocalSites> {
    let procedures = al_insight::calls::node_effect_sites(scope, tree, source);
    let mut counts = HashMap::new();
    for sites in &procedures {
        *counts.entry(sites.name.identifier_key()).or_insert(0usize) += 1;
    }
    let overloads = if counts.contains_key("commit") {
        CommitOverloads::in_object(scope, source)
    } else {
        CommitOverloads::default()
    };
    let mut local = Vec::new();
    for mut sites in procedures {
        // Caller bodies are pooled by name before the graph chooses a
        // subscriber, event or procedure node. Count across all three roles.
        let ambiguous_caller = counts[&sites.name.identifier_key()] > 1;
        let ignore_local_commit = overloads.retain_builtin(scope, &mut sites);
        if is_diagnostic_anchor(&sites)
            || ambiguous_caller
            || ignore_local_commit
            || sites.attributes.iter().any(|(name, _)| {
                name.eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER)
            })
        {
            local.push(LocalSites {
                sites,
                calls: CallEvidence {
                    ambiguous_caller,
                    ignore_local_commit,
                },
            });
        }
    }
    local
}

fn file_sites(
    file: &al_workspace::IndexedFile,
) -> Result<Vec<ObjectSites>, al_insight::calls::SourceGraphError> {
    let (source, tree) = (file.entry.0.as_str(), &file.entry.1);
    let mut objects = Vec::new();
    for object in &file.objects {
        let kind = al_insight::calls::declared_object_kind(&file.path, &object.kind)?;
        al_insight::calls::declared_object_id(&file.path, object.id, kind)?;
        let scope = al_insight::calls::object_node(tree, object);
        let procedures = object_sites(scope, tree, source);
        if !procedures.is_empty() {
            objects.push(ObjectSites {
                name: object.name.clone(),
                kind,
                procedures,
            });
        }
    }
    Ok(objects)
}

/// Both rules over the effects of every procedure and the resolved graph,
/// sorted by file and position.
fn lint_effects(
    effects: &[&ProcedureEffects<'_>],
    call_graph: &CallGraph,
) -> Vec<WorkspaceLintDiagnostic> {
    if effects.is_empty() {
        return Vec::new();
    }
    // Several procedures can share a node, such as a table's field triggers,
    // so each node keeps every effect.
    let mut by_node: HashMap<NodeId, Vec<&ProcedureEffects<'_>>> = HashMap::new();
    for &effect in effects {
        by_node.entry(effect.node).or_default().push(effect);
    }

    let mut diagnostics = Vec::new();
    let mut seen: HashSet<(&'static str, PathBuf, u32, u32)> = HashSet::new();

    lint_commits(effects, &by_node, call_graph, &mut diagnostics, &mut seen);
    lint_try_stacks(effects, &by_node, call_graph, &mut diagnostics, &mut seen);

    diagnostics.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
            .then(a.code.cmp(b.code))
    });
    diagnostics
}

fn lint_commits(
    effects: &[&ProcedureEffects<'_>],
    by_node: &HashMap<NodeId, Vec<&ProcedureEffects<'_>>>,
    graph: &CallGraph,
    out: &mut Vec<WorkspaceLintDiagnostic>,
    seen: &mut HashSet<(&'static str, PathBuf, u32, u32)>,
) {
    for effect in effects.iter().filter(|effect| effect.reportable) {
        for commit in effect.commits.iter() {
            // Same-procedure ordering is exact: only a write textually before
            // this Commit() is evidence of an earlier mutation.
            let local_write = effect
                .writes
                .iter()
                .filter(|write| write.byte_start < commit.byte_start)
                .min_by_key(|write| write.byte_start);

            let upstream_path = find_upstream_write_path(effect.node, by_node, graph);

            let reason = if let Some(write) = local_write {
                format!("{} occurs earlier in this procedure", write.label)
            } else if let Some(path) = upstream_path {
                format!(
                    "a caller can reach this commit after a database change on transaction path {}",
                    format_path(graph, &path)
                )
            } else if let Some((object, event)) = &effect.subscriber_target {
                format!(
                    "this subscriber runs after database-changing event {object}::{event} resolved from workspace/dependency symbols"
                )
            } else {
                continue;
            };

            push_once(
                out,
                seen,
                WorkspaceLintDiagnostic {
                    code: COMMIT_AFTER_DATABASE_CHANGE,
                    message: format!(
                        "{}; Commit() can finalize the transaction and prevent callers from rolling a database change back.",
                        capitalize(&reason)
                    ),
                    file: effect.file.to_path_buf(),
                    range: lsp_range(commit.range),
                    severity: WorkspaceLintSeverity::Warning,
                },
            );
        }
    }
}

fn lint_try_stacks(
    effects: &[&ProcedureEffects<'_>],
    by_node: &HashMap<NodeId, Vec<&ProcedureEffects<'_>>>,
    graph: &CallGraph,
    out: &mut Vec<WorkspaceLintDiagnostic>,
    seen: &mut HashSet<(&'static str, PathBuf, u32, u32)>,
) {
    for root in effects.iter().filter(|effect| effect.is_try_function) {
        let reachable = reachable_callees_with_paths(root.node, graph);
        for (node, path) in reachable {
            let Some(group) = by_node.get(&node) else {
                // A genuinely symbol-only dependency has no body from which a
                // write can be proven. Source-backed dependencies are present
                // in `by_node` and participate normally.
                continue;
            };
            for &effect in group {
                for write in effect.writes.iter() {
                    let (file, range, message) = if effect.reportable {
                        (
                        effect.file.to_path_buf(),
                        lsp_range(write.range),
                        format!(
                            "{} is reachable from [TryFunction] through {}; database changes in a try-function call stack are not rolled back when the try call fails.",
                            write.label,
                            format_path(graph, &path)
                        ),
                    )
                    } else if root.reportable {
                        // The dependency body is known, but editor diagnostics
                        // must point into the user's project. Anchor the warning on
                        // the project TryFunction declaration and name the proven
                        // external write/path in the message.
                        (
                        root.file.to_path_buf(),
                        root.declaration_range,
                        format!(
                            "{} in dependency source is reachable from this [TryFunction] through {}; database changes in a try-function call stack are not rolled back when the try call fails.",
                            write.label,
                            format_path(graph, &path)
                        ),
                    )
                    } else {
                        continue;
                    };
                    push_once(
                        out,
                        seen,
                        WorkspaceLintDiagnostic {
                            code: DATABASE_WRITE_IN_TRY_STACK,
                            message,
                            file,
                            range,
                            severity: WorkspaceLintSeverity::Warning,
                        },
                    );
                }
            }
        }
    }
}

fn push_once(
    out: &mut Vec<WorkspaceLintDiagnostic>,
    seen: &mut HashSet<(&'static str, PathBuf, u32, u32)>,
    diagnostic: WorkspaceLintDiagnostic,
) {
    let key = (
        diagnostic.code,
        diagnostic.file.clone(),
        diagnostic.range.start.line,
        diagnostic.range.start.character,
    );
    if seen.insert(key) {
        out.push(diagnostic);
    }
}

/// Search callers of `start` for a write or a resolved post-write subscriber.
/// `EventSubscription` is metadata (`subscriber -> event`), not a
/// runtime call direction, so it is excluded from transaction traversal.
fn find_upstream_write_path(
    start: NodeId,
    effects: &HashMap<NodeId, Vec<&ProcedureEffects<'_>>>,
    graph: &CallGraph,
) -> Option<Vec<NodeId>> {
    // Edges carry no overload identity. A call to one declaration cannot
    // establish that a different declaration's commit or callees ran.
    let ambiguous = |node| {
        effects.get(&node).is_some_and(|group| {
            group.len() > 1 || group.iter().any(|effect| effect.ambiguous_caller)
        })
    };
    if ambiguous(start) {
        return None;
    }
    let mut queue = VecDeque::from([(start, vec![start])]);
    let mut visited = HashSet::from([start]);
    while let Some((node, reverse_path)) = queue.pop_front() {
        for edge in graph
            .callers_of(node)
            .iter()
            .filter(|edge| edge.kind != EdgeKind::EventSubscription)
        {
            if edge.kind == EdgeKind::DirectCall
                && effects.get(&edge.from).is_some_and(|group| {
                    group
                        .iter()
                        .any(|effect| effect.ignored_commit_edge == Some(node))
                })
            {
                continue;
            }
            if !visited.insert(edge.from) || ambiguous(edge.from) {
                continue;
            }
            let mut next = reverse_path.clone();
            next.push(edge.from);
            if effects.get(&edge.from).is_some_and(|group| {
                group
                    .iter()
                    .any(|effect| !effect.writes.is_empty() || effect.subscriber_target.is_some())
            }) {
                next.reverse();
                return Some(next);
            }
            queue.push_back((edge.from, next));
        }
    }
    None
}

fn reachable_callees_with_paths(start: NodeId, graph: &CallGraph) -> Vec<(NodeId, Vec<NodeId>)> {
    let mut found = Vec::new();
    let mut queue = VecDeque::from([(start, vec![start])]);
    let mut visited = HashSet::from([start]);
    while let Some((node, path)) = queue.pop_front() {
        found.push((node, path.clone()));
        for edge in graph
            .callees_of(node)
            .iter()
            .filter(|edge| edge.kind != EdgeKind::EventSubscription)
        {
            if visited.insert(edge.to) {
                let mut next = path.clone();
                next.push(edge.to);
                queue.push_back((edge.to, next));
            }
        }
    }
    found
}

fn format_path(graph: &CallGraph, path: &[NodeId]) -> String {
    path.iter()
        .map(|id| {
            graph
                .node_info(*id)
                .map(|info| format!("{}::{}", info.object, info.name))
                .unwrap_or_else(|| format!("node#{}", id.0))
        })
        .collect::<Vec<_>>()
        .join(" -> ")
}

#[cfg(test)]
fn collect_effects(
    file_index: &al_source::file_index::FileIndex,
    insight: &InsightGraph,
    reportable: bool,
) -> Result<Vec<ProcedureEffects<'static>>, al_insight::calls::SourceGraphError> {
    // One row per object declaration: a file declaring a table and then a
    // codeunit yields both, and each object's walk stays inside its own
    // declaration so the codeunit's procedures are not credited to the table.
    let snapshot = al_insight::calls::indexed_objects(file_index);
    let mut effects = Vec::new();

    for (path, object) in snapshot {
        let object_kind = al_insight::calls::declared_object_kind(&path, &object.kind)?;
        al_insight::calls::declared_object_id(&path, object.id, object_kind)?;
        let entry = file_index.cached_parse_entry(&path).ok_or_else(|| {
            al_insight::calls::SourceGraphError::MissingCachedParse { path: path.clone() }
        })?;
        let (source, tree) = (entry.0.as_str(), &entry.1);
        let scope = al_insight::calls::object_node(tree, &object);
        for LocalSites { sites, calls } in object_sites(scope, tree, source) {
            effects.extend(procedure_effects(
                Cow::Owned(path.clone()),
                &object.name,
                object_kind,
                Cow::Owned(sites),
                calls,
                insight,
                reportable,
            ));
        }
    }
    Ok(effects)
}

/// [`collect_effects`] for summarized dependency files, whose effect sites
/// were read from the tree when the summary was built.
fn collect_summary_effects<'a>(
    files: &[al_insight::calls::SummarizedFile<'a>],
    insight: &InsightGraph,
    reportable: bool,
) -> Result<Vec<ProcedureEffects<'a>>, al_insight::calls::SourceGraphError> {
    let mut effects = Vec::new();
    // Each object's effects under its own name, as the tree path does.
    for (path, object) in files
        .iter()
        .flat_map(|(path, file)| file.objects.iter().map(move |object| (*path, object)))
    {
        let object_kind = al_insight::calls::declared_object_kind(path, &object.kind)?;
        al_insight::calls::declared_object_id(path, object.id, object_kind)?;
        for sites in &object.effects {
            effects.extend(procedure_effects(
                Cow::Borrowed(path),
                &object.name,
                object_kind,
                Cow::Borrowed(sites),
                CallEvidence::default(),
                insight,
                reportable,
            ));
        }
    }
    Ok(effects)
}

/// Resolve one procedure's effect sites against the graph. `None` when the
/// graph has no callable node for it.
fn procedure_effects<'a>(
    path: Cow<'a, Path>,
    object_name: &str,
    object_kind: ObjectKind,
    sites: Cow<'a, ProcedureEffectSites>,
    calls: CallEvidence,
    insight: &InsightGraph,
    reportable: bool,
) -> Option<ProcedureEffects<'a>> {
    let attributes = &sites.attributes;
    let node_key = callable_key(object_kind, object_name, &sites.name, attributes);
    let index = insight.get_node(&node_key)?;
    let node = NodeId::from(index);
    let is_try_function = is_try_function(&sites);
    // Only table triggers imply a database write. A codeunit can publish an
    // event with exactly the same name, or share the table's object name.
    let subscriber_target = if matches!(node_key, NodeKey::Subscriber(..)) {
        insight
            .subscribed_event(index)
            .and_then(|(kind, object, event)| {
                (kind == ObjectKind::Table && is_post_database_event(event))
                    .then(|| (object.to_owned(), event.to_owned()))
            })
    } else {
        None
    };

    let declaration_range = lsp_range(sites.declaration_range);
    let (writes, commits) = match sites {
        Cow::Borrowed(sites) => (
            Cow::Borrowed(&*sites.writes),
            Cow::Borrowed(&*sites.commits),
        ),
        Cow::Owned(sites) => (
            Cow::Owned(sites.writes.into_vec()),
            Cow::Owned(sites.commits.into_vec()),
        ),
    };
    let ignored_commit_edge = if calls.ignore_local_commit {
        CallGraph::node_id_for(
            insight,
            &NodeKey::Procedure(object_kind, object_name.identifier_key(), "commit".into()),
        )
    } else {
        None
    };
    Some(ProcedureEffects {
        node,
        ambiguous_caller: calls.ambiguous_caller,
        ignored_commit_edge,
        file: path,
        declaration_range,
        reportable,
        is_try_function,
        writes,
        commits,
        subscriber_target,
    })
}

fn lsp_range(range: SourceRange) -> Range {
    al_syntax::types::SyntaxRange::from(range).into()
}

fn callable_key(
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    attributes: &[(String, String)],
) -> NodeKey {
    let object = object_name.identifier_key();
    let procedure = procedure_name.identifier_key();
    if attributes
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER))
    {
        NodeKey::Subscriber(object_kind, object, procedure)
    } else if attributes
        .iter()
        .any(|(name, _)| al_symbols::EventType::from_attribute(name).is_some())
    {
        NodeKey::Event(object_kind, object, procedure)
    } else {
        NodeKey::Procedure(object_kind, object, procedure)
    }
}

fn is_post_database_event(event: &str) -> bool {
    // Only the platform events imply a write. A table can declare its own
    // integration event named OnAfterModify without touching the database.
    matches!(
        event.to_ascii_lowercase().as_str(),
        "onafterinsertevent" | "onaftermodifyevent" | "onafterdeleteevent" | "onafterrenameevent"
    )
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    /// A project subscriber that commits after a dependency event.
    const SUBSCRIBER_TO_DEPENDENCY: &str = r#"codeunit 50100 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Dependency Publisher", 'OnAfterMutate', '', false, false)]
    local procedure AfterDependencyMutation()
    begin
        Commit();
    end;
}"#;

    /// Dependency source that writes and then raises the event above.
    const DEPENDENCY_PUBLISHER: &str = r#"codeunit 70000 "Dependency Publisher"
{
    procedure Mutate()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
        OnAfterMutate();
    end;

    [IntegrationEvent(false, false)]
    local procedure OnAfterMutate()
    begin
    end;
}"#;

    /// A project try function that calls into dependency source.
    const TRY_DEPENDENCY: &str = r#"codeunit 50100 "Try Dependency"
{
    [TryFunction]
    procedure TryDependencyWrite()
    var
        Writer: Codeunit "Dependency Writer";
    begin
        Writer.WriteCustomer();
    end;
}"#;

    /// Dependency source that writes.
    pub(crate) const DEPENDENCY_WRITER: &str = r#"codeunit 70001 "Dependency Writer"
{
    procedure WriteCustomer()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
    end;
}"#;

    /// The writer above, declared after a table in the same file, as
    /// packages that group objects in one file ship it.
    const DEPENDENCY_TABLE_THEN_WRITER: &str = r#"table 70050 "Dependency Buffer"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
    }
}

codeunit 70001 "Dependency Writer"
{
    procedure WriteCustomer()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
    end;
}"#;

    fn workspace(files: &[(&str, &str)]) -> Workspace {
        let ws = Workspace::new();
        for (name, source) in files {
            ws.file_index.add_file(
                PathBuf::from(format!("/project/{name}")),
                source.to_string(),
            );
        }
        ws
    }

    pub(crate) fn install_dependency_source_package(
        workspace: &Workspace,
        sources: &[(&str, &str)],
    ) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let app_path = directory.path().join("Dependency_Source.app");
        let manifest = r#"<?xml version="1.0" encoding="utf-8"?>
<Package><App Id="00000000-0000-0000-0000-000000000099" Name="Dependency Source" Publisher="Test" Version="1.0.0.0" /></Package>"#;
        let symbols = r#"{
  "Codeunits": [
    { "Id": 70000, "Name": "Dependency Publisher", "Methods": [] },
    { "Id": 70001, "Name": "Dependency Writer", "Methods": [] }
  ]
}"#;

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"NAVX");
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 28]);
        let mut archive_bytes = Vec::new();
        {
            let mut archive = zip::ZipWriter::new(Cursor::new(&mut archive_bytes));
            let options = zip::write::SimpleFileOptions::default();
            archive.start_file("NavxManifest.xml", options).unwrap();
            archive.write_all(manifest.as_bytes()).unwrap();
            archive.start_file("SymbolReference.json", options).unwrap();
            archive.write_all(symbols.as_bytes()).unwrap();
            for (path, source) in sources {
                archive.start_file(*path, options).unwrap();
                archive.write_all(source.as_bytes()).unwrap();
            }
            archive.finish().unwrap();
        }
        bytes.extend_from_slice(&archive_bytes);
        std::fs::write(&app_path, bytes).unwrap();
        let loaded = workspace
            .symbols
            .load_packages(std::slice::from_ref(&app_path))
            .expect("valid dependency package");
        assert_eq!(loaded.len(), 1);
        workspace.invalidate_insight_graph();
        directory
    }

    pub(crate) fn open_and_index(ws: &Workspace, uri: &url::Url, text: &str) {
        ws.documents
            .replace_or_open(uri.clone(), text.to_string())
            .unwrap();
        al_workspace::on_document_change(ws, uri, text);
    }

    /// The cached findings must equal a fresh computation, on a repeat ask
    /// and after edits in another file that add and then remove a finding.
    #[test]
    fn cached_findings_match_a_fresh_computation_across_edits() {
        let ws = Workspace::new();
        let caller = url::Url::parse("file:///proj/Caller.al").unwrap();
        let helper = url::Url::parse("file:///proj/Helper.al").unwrap();
        let caller_with_write = r#"codeunit 50100 "Caller"
{
    procedure Start()
    var
        Customer: Record Customer;
        Helper: Codeunit "Helper";
    begin
        Customer.Modify();
        Helper.Run();
    end;
}"#;
        let helper_without_commit = r#"codeunit 50101 "Helper"
{
    procedure Run()
    begin
    end;
}"#;
        let helper_with_commit = r#"codeunit 50101 "Helper"
{
    procedure Run()
    begin
        Commit();
    end;
}"#;
        let check = |expect_commit_finding: bool| {
            let cached = format!("{:?}", transaction_lints(&ws).unwrap());
            assert_eq!(cached, format!("{:?}", transaction_lints(&ws).unwrap()));
            assert_eq!(
                cached,
                format!("{:?}", compute_transaction_lints(&ws).unwrap())
            );
            assert_eq!(
                cached.contains(COMMIT_AFTER_DATABASE_CHANGE),
                expect_commit_finding,
                "{cached}"
            );
        };

        open_and_index(&ws, &caller, caller_with_write);
        open_and_index(&ws, &helper, helper_without_commit);
        check(false);

        open_and_index(&ws, &helper, helper_with_commit);
        check(true);

        open_and_index(
            &ws,
            &caller,
            &caller_with_write.replace("        Customer.Modify();\n", ""),
        );
        check(false);
    }

    /// The pass reads the node table of the cached graph. After an edit that
    /// adds an object, a second pass must see the new nodes and give the
    /// findings a graph with its own copy of the nodes gives.
    #[test]
    fn a_pass_after_an_edit_adding_an_object_sees_its_nodes() {
        let ws = Workspace::new();
        let caller = url::Url::parse("file:///proj/Caller.al").unwrap();
        let helper = url::Url::parse("file:///proj/Helper.al").unwrap();
        let with_copied_nodes = || {
            let (insight, cached) = ws.get_or_build_call_graph().unwrap();
            drop(cached);
            let mut call_graph = CallGraph::build_from_insight(&insight);
            al_insight::calls::resolve_all_workspace_call_edges(
                &ws.file_index,
                &ws.symbols,
                &insight,
                &mut call_graph,
            )
            .unwrap();
            let effects = collect_effects(&ws.file_index, &insight, true).unwrap();
            format!(
                "{:?}",
                lint_effects(&effects.iter().collect::<Vec<_>>(), &call_graph)
            )
        };
        open_and_index(
            &ws,
            &caller,
            r#"codeunit 50100 "Caller"
{
    procedure Start()
    var
        Customer: Record Customer;
        Helper: Codeunit "Helper";
    begin
        Customer.Modify();
        Helper.Run();
    end;
}"#,
        );
        let before = format!("{:?}", transaction_lints(&ws).unwrap());
        assert!(!before.contains(COMMIT_AFTER_DATABASE_CHANGE), "{before}");
        assert_eq!(before, with_copied_nodes());

        open_and_index(
            &ws,
            &helper,
            r#"codeunit 50101 "Helper"
{
    procedure Run()
    begin
        Commit();
    end;
}"#,
        );
        let after = format!("{:?}", transaction_lints(&ws).unwrap());
        assert!(after.contains("Caller::Start -> Helper::Run"), "{after}");
        assert_eq!(after, with_copied_nodes());
    }

    #[test]
    fn commit_after_local_write_is_reported() {
        let ws = workspace(&[(
            "Local.al",
            r#"codeunit 50100 "Local"
{
    procedure Post()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
        Commit();
    end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE),
            "expected commit diagnostic, got {diagnostics:?}"
        );
    }

    /// A file declaring a table and then a codeunit: the codeunit's
    /// procedures were looked up under the table's name, found no graph node,
    /// and its commit went unreported.
    #[test]
    fn commit_in_the_second_object_of_a_file_is_reported() {
        let ws = workspace(&[(
            "Posting.al",
            r#"table 50200 "Posting Buffer"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
    }
}

codeunit 50100 "Local"
{
    procedure Post()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
        Commit();
    end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE)
            .unwrap_or_else(|| panic!("expected commit diagnostic, got {diagnostics:?}"));
        assert_eq!(
            diagnostic.range.start.line, 15,
            "on the codeunit's Commit()"
        );
    }

    #[test]
    fn commit_in_transitive_callee_is_reported() {
        let ws = workspace(&[(
            "Stack.al",
            r#"codeunit 50100 "Stack"
{
    procedure Start()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
        Finish();
    end;

    local procedure Finish()
    begin
        Commit();
    end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE)
            .expect("transitive commit must be reported");
        assert!(diagnostic.message.contains("Stack::Start -> Stack::Finish"));
    }

    #[test]
    fn write_in_transitive_try_stack_is_reported() {
        let ws = workspace(&[(
            "Try.al",
            r#"codeunit 50100 "Try Stack"
{
    [TryFunction]
    procedure TryPost()
    begin
        WriteCustomer();
    end;

    local procedure WriteCustomer()
    var
        Customer: Record Customer;
    begin
        Customer.Insert();
    end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == DATABASE_WRITE_IN_TRY_STACK)
            .expect("try-stack write must be reported");
        assert!(diagnostic
            .message
            .contains("Try Stack::TryPost -> Try Stack::WriteCustomer"));
    }

    #[test]
    fn temporary_record_write_is_not_reported() {
        let ws = workspace(&[(
            "Temp.al",
            r#"codeunit 50100 "Temporary"
{
    [TryFunction]
    procedure FillBuffer()
    var
        Buffer: Record Customer temporary;
    begin
        Buffer.Insert();
        Commit();
    end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert!(
            diagnostics.is_empty(),
            "temporary writes are not database changes: {diagnostics:?}"
        );
    }

    #[test]
    fn internal_event_effects_are_keyed_to_the_publisher() {
        assert_eq!(
            callable_key(
                ObjectKind::Codeunit,
                "Orders",
                "OnPosted",
                &[
                    ("NonDebuggable".to_owned(), String::new()),
                    (
                        "InternalEvent".to_owned(),
                        "[InternalEvent(false)]".to_owned()
                    ),
                ]
            ),
            NodeKey::Event(
                ObjectKind::Codeunit,
                "orders".to_owned(),
                "onposted".to_owned()
            ),
        );
    }

    #[test]
    fn subscriber_commit_uses_the_resolved_publisher_kind_and_id() {
        let ws = workspace(&[(
            "Subscriber.al",
            r#"codeunit 50100 Listeners
{
    [EventSubscriber(ObjectType::Table, 18, 'OnAfterModifyEvent', '', false, false)]
    local procedure ById()
    begin
        Commit();
    end;

    [EventSubscriber(ObjectType::Table, Database:: /* old, new */ Customer, 'OnAfterModifyEvent', '', false, false)]
    local procedure Commented()
    begin
        Commit();
    end;

    [EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterModifyEvent', '', false, false)]
    local procedure Named()
    begin
        Commit();
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::Customer, 'OnAfterModifyEvent', '', false, false)]
    local procedure WrongKind()
    begin
        Commit();
    end;
}"#,
        )]);
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".into(),
            package: "Base Application".into(),
            ..Default::default()
        }]);
        let diagnostics = transaction_lints(&ws).unwrap();
        let lines: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE)
            .map(|d| d.range.start.line)
            .collect();
        assert_eq!(lines, [5, 11, 17], "{diagnostics:#?}");
    }

    #[test]
    fn subscriber_to_a_codeunit_event_named_like_a_table_trigger_has_no_implied_write() {
        let ws = workspace(&[
            (
                "Publisher.al",
                r#"codeunit 50100 Publisher
{
    [IntegrationEvent(false, false)]
    local procedure OnAfterModifyEvent() begin end;
}"#,
            ),
            (
                "Listeners.al",
                r#"codeunit 50101 Listeners
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterChange()
    begin
        Commit();
    end;
}"#,
            ),
        ]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn post_write_subscriber_propagates_to_a_delegated_commit() {
        let ws = workspace(&[
            (
                "Entry.al",
                "table 50101 Entry { fields { field(1; Id; Integer) { } } }",
            ),
            (
                "Namesake.al",
                "codeunit 50102 Namesake { procedure Commit() begin end; }",
            ),
            (
                "Listeners.al",
                r#"codeunit 50100 Listeners
{
    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterChange()
    begin
        Relay();
    end;

    local procedure Relay()
    begin
        Finish();
    end;

    local procedure Finish()
    var
        Helper: Codeunit Namesake;
    begin
        Helper.Commit();
        Message('COMMIT();');
        // Commit();
        /* Commit(); */
        COMMIT();
    end;

    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnBeforeModifyEvent', '', false, false)]
    local procedure BeforeChange()
    begin
        Early();
    end;

    local procedure Early()
    begin
        Commit();
    end;
}"#,
            ),
        ]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        let warning = &diagnostics[0];
        assert_eq!(warning.code, COMMIT_AFTER_DATABASE_CHANGE);
        assert_eq!(warning.range.start.line, 21);
        assert!(warning
            .message
            .contains("Listeners::AfterChange -> Listeners::Relay -> Listeners::Finish"));
    }

    #[test]
    fn delegated_commit_requires_an_unambiguous_path_and_a_platform_event() {
        let ws = workspace(&[
            (
                "Entry.al",
                r#"table 50101 Entry
{
    fields { field(1; Id; Integer) { } }
    [IntegrationEvent(false, false)]
    local procedure OnAfterModify() begin end;
}"#,
            ),
            (
                "Listeners.al",
                r#"codeunit 50100 Listeners
{
    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterChange()
    begin
        Finish();
        Relay();
        Commit(1);
        RealFinish();
    end;

    local procedure Finish() begin end;
    local procedure Finish(N: Integer) begin Commit(); end;
    local procedure Relay() begin end;
    local procedure Relay(N: Integer) begin Uncalled(); end;
    local procedure Uncalled() begin Commit(); end;
    local procedure Commit(N: Integer) begin end;
    local procedure RealFinish() begin COMMIT(); end;

    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnAfterModify', '', false, false)]
    local procedure CustomChange() begin CustomFinish(); end;
    local procedure CustomFinish() begin Commit(); end;
}"#,
            ),
        ]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(diagnostics[0].code, COMMIT_AFTER_DATABASE_CHANGE);
        assert_eq!(diagnostics[0].range.start.line, 17);
        assert!(diagnostics[0].message.contains("Listeners::RealFinish"));
    }

    #[test]
    fn subscriber_overloads_and_builtin_commits_do_not_invent_calls() {
        let listeners = r#"codeunit 50100 Listeners
{
    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterChange() begin end;
    local procedure AfterChange(N: Integer) begin Finish(); end;
    local procedure Finish() begin Commit(); end;

    [EventSubscriber(ObjectType::Table, Database::Entry, 'OnAfterInsertEvent', '', false, false)]
    local procedure AfterInsert() begin RealFinish(); end;
    local procedure RealFinish() begin COMMIT(); end;
    local procedure Commit(N: Integer) begin Uncalled(); end;
    local procedure Uncalled() begin Commit(); end;
}"#;
        for (source, expected) in [
            (listeners.to_owned(), vec![9]),
            (
                listeners.replace("COMMIT();", "Commit(1); COMMIT();"),
                vec![9, 11],
            ),
        ] {
            let ws = workspace(&[
                (
                    "Entry.al",
                    "table 50101 Entry { fields { field(1; Id; Integer) { } } }",
                ),
                ("Listeners.al", &source),
            ]);
            let diagnostics = transaction_lints(&ws).unwrap();
            let lines: Vec<_> = diagnostics
                .iter()
                .filter(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE)
                .map(|d| d.range.start.line)
                .collect();
            assert_eq!(lines, expected, "{diagnostics:#?}");
        }
    }

    #[test]
    fn a_zero_argument_local_commit_shadows_the_builtin_only_in_its_object() {
        let ws = workspace(&[(
            "Both.al",
            r#"codeunit 50100 Shadowed
{
    procedure Post() var Row: RecordRef; begin Row.Insert(); Commit(); end;
    local procedure Commit() begin end;
}
codeunit 50101 Real
{
    procedure Post() var Row: RecordRef; begin Row.Insert(); Commit(/* empty */); end;
}"#,
        )]);
        let diagnostics = transaction_lints(&ws).unwrap();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(diagnostics[0].code, COMMIT_AFTER_DATABASE_CHANGE);
        assert_eq!(diagnostics[0].range.start.line, 7);
    }

    #[test]
    fn dependency_post_write_event_marks_subscriber_commit() {
        let ws = workspace(&[(
            "Subscriber.al",
            r#"codeunit 50100 "Subscriber"
{
    [EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterCustomerModify()
    begin
        Commit();
    end;
}"#,
        )]);
        // The target object comes from dependency symbols in production. A
        // minimal symbol entry is enough to prove the same resolution path.
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            ..Default::default()
        }]);
        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == COMMIT_AFTER_DATABASE_CHANGE)
            .expect("post-write dependency event must make Commit unsafe");
        assert!(diagnostic.message.contains("dependency symbols"));
    }

    #[test]
    fn dependency_source_write_and_event_reach_project_commit() {
        let ws = workspace(&[("Subscriber.al", SUBSCRIBER_TO_DEPENDENCY)]);
        let _package = install_dependency_source_package(
            &ws,
            &[("src/DependencyPublisher.al", DEPENDENCY_PUBLISHER)],
        );

        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == COMMIT_AFTER_DATABASE_CHANGE)
            .expect("dependency source write/event stack must reach project Commit");
        assert!(diagnostic.message.contains("Dependency Publisher::Mutate"));
        assert!(!diagnostic.message.contains("dependency symbols"));
    }

    #[test]
    fn project_try_function_reports_write_inside_dependency_source() {
        let ws = workspace(&[("TryDependency.al", TRY_DEPENDENCY)]);
        let _package = install_dependency_source_package(
            &ws,
            &[("src/DependencyWriter.al", DEPENDENCY_WRITER)],
        );

        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == DATABASE_WRITE_IN_TRY_STACK)
            .expect("dependency source write must be visible from project TryFunction");
        assert_eq!(diagnostic.file, PathBuf::from("/project/TryDependency.al"));
        assert!(diagnostic.message.contains("in dependency source"));
        assert!(diagnostic
            .message
            .contains("Dependency Writer::WriteCustomer"));
    }

    /// The summarized file's effects were looked up under its first object,
    /// the table, so the codeunit's write was dropped.
    #[test]
    fn try_function_reports_a_dependency_write_in_the_second_object_of_a_file() {
        let ws = workspace(&[("TryDependency.al", TRY_DEPENDENCY)]);
        let _package = install_dependency_source_package(
            &ws,
            &[("src/DependencyWriter.al", DEPENDENCY_TABLE_THEN_WRITER)],
        );

        let diagnostics = transaction_lints(&ws).unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == DATABASE_WRITE_IN_TRY_STACK)
            .unwrap_or_else(|| panic!("expected a try stack diagnostic, got {diagnostics:?}"));
        assert!(diagnostic
            .message
            .contains("database write Customer.Modify() in dependency source"));
        assert!(diagnostic
            .message
            .contains("Dependency Writer::WriteCustomer"));
    }

    #[test]
    fn try_stack_follows_record_event_into_subscriber_body() {
        let ws = workspace(&[(
            "EventStack.al",
            r#"codeunit 50100 "Event Stack"
{
    [TryFunction]
    procedure TryModifyCustomer()
    var
        Customer: Record Customer;
    begin
        Customer.Modify(true);
    end;

    [EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterCustomerModify()
    var
        Vendor: Record Vendor;
    begin
        Vendor.Modify();
    end;
}"#,
        )]);
        ws.symbols.add_entries(&[
            al_symbols::SymbolEntry {
                kind: ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                package: "Base Application".to_string(),
                ..Default::default()
            },
            al_symbols::SymbolEntry {
                kind: ObjectKind::Table,
                id: 23,
                name: "Vendor".to_string(),
                package: "Base Application".to_string(),
                ..Default::default()
            },
        ]);

        let diagnostics = transaction_lints(&ws).unwrap();
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == DATABASE_WRITE_IN_TRY_STACK
                    && diagnostic.message.contains("Vendor.Modify")
                    && diagnostic.message.contains(
                        "Event Stack::TryModifyCustomer -> Event Stack::AfterCustomerModify",
                    )
            }),
            "record event must reach subscriber body: {diagnostics:?}"
        );
    }

    /// The pipeline before dependency source was kept as summaries: the
    /// dependency files parsed into a `FileIndex`, their edges and effects
    /// read from the trees. `sources` are the package's embedded files.
    fn lints_from_dependency_trees(
        ws: &Workspace,
        sources: &[(&str, &str)],
    ) -> Vec<WorkspaceLintDiagnostic> {
        let (insight, cached_call_graph) = ws.get_or_build_call_graph().unwrap();
        drop(cached_call_graph);
        let mut call_graph = CallGraph::build_from_insight(&insight);
        al_insight::calls::resolve_all_workspace_call_edges(
            &ws.file_index,
            &ws.symbols,
            &insight,
            &mut call_graph,
        )
        .unwrap();
        let summaries = ws.get_or_build_dependency_source_index().unwrap();
        let trees = al_source::file_index::FileIndex::new();
        for (path, file) in summaries.files() {
            let (_, source) = sources
                .iter()
                .find(|(archive_path, _)| *archive_path == file.archive_path)
                .expect("every summarized file comes from the fixture");
            trees.add_file(path.to_path_buf(), source.to_string());
        }
        assert_eq!(trees.object_info.len(), sources.len());
        al_insight::calls::resolve_all_workspace_call_edges(
            &trees,
            &ws.symbols,
            &insight,
            &mut call_graph,
        )
        .unwrap();
        let mut effects = collect_effects(&ws.file_index, &insight, true).unwrap();
        effects.extend(collect_effects(&trees, &insight, false).unwrap());
        lint_effects(&effects.iter().collect::<Vec<_>>(), &call_graph)
    }

    #[test]
    fn dependency_summaries_lint_like_dependency_trees() {
        // (project file name, its source, the dependency package's files)
        type Fixture<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let fixtures: [Fixture<'_>; 4] = [
            (
                "Subscriber.al",
                SUBSCRIBER_TO_DEPENDENCY,
                &[("src/DependencyPublisher.al", DEPENDENCY_PUBLISHER)],
            ),
            (
                "TryDependency.al",
                TRY_DEPENDENCY,
                &[("src/DependencyWriter.al", DEPENDENCY_WRITER)],
            ),
            (
                "TryDependency.al",
                TRY_DEPENDENCY,
                &[
                    ("src/DependencyPublisher.al", DEPENDENCY_PUBLISHER),
                    ("src/DependencyWriter.al", DEPENDENCY_WRITER),
                ],
            ),
            (
                "TryDependency.al",
                TRY_DEPENDENCY,
                &[("src/DependencyWriter.al", DEPENDENCY_TABLE_THEN_WRITER)],
            ),
        ];
        for (name, project_source, dependency_sources) in fixtures {
            let ws = workspace(&[(name, project_source)]);
            let _package = install_dependency_source_package(&ws, dependency_sources);
            let from_summaries = transaction_lints(&ws).unwrap();
            assert!(
                !from_summaries.is_empty(),
                "{name}: the fixture reports something"
            );
            assert_eq!(
                from_summaries,
                lints_from_dependency_trees(&ws, dependency_sources),
                "{name}"
            );
        }
    }

    #[test]
    fn no_effect_sites_skip_the_graph_until_an_edit_makes_a_warning_possible() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///project/Billing.al").unwrap();
        let subscriber = r#"codeunit 50102 Billing {
            [EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterModifyEvent', '', false, false)]
            local procedure AfterChange() begin Message('Commit()'); end;
        }"#;
        open_and_index(&ws, &uri, subscriber);
        assert!(transaction_lints(&ws).unwrap().is_empty());
        assert_eq!(ws.call_graph_build_count(), 0);

        let plain = "codeunit 50102 Billing { procedure Fee() begin Message('Commit()'); end; }";
        open_and_index(&ws, &uri, plain);
        assert!(transaction_lints(&ws).unwrap().is_empty());
        assert_eq!(ws.call_graph_build_count(), 0);
        open_and_index(&ws, &uri, &plain.replace("Fee", "Amount"));
        assert!(transaction_lints(&ws).unwrap().is_empty());
        assert_eq!(ws.call_graph_build_count(), 0);

        open_and_index(&ws, &uri, "codeunit 50102 Billing { procedure Post() var R: RecordRef; begin R.Insert(); Commit(); end; }");
        let found = transaction_lints(&ws).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, COMMIT_AFTER_DATABASE_CHANGE);
        let built = ws.call_graph_build_count();
        assert!(built > 0);
        open_and_index(&ws, &uri, plain);
        assert!(transaction_lints(&ws).unwrap().is_empty());
        assert_eq!(ws.call_graph_build_count(), built);
    }

    #[test]
    fn no_write_means_no_transaction_diagnostic() {
        let ws = workspace(&[(
            "Clean.al",
            r#"codeunit 50100 "Clean"
{
    procedure Work()
    begin
        Message('No write');
    end;
}"#,
        )]);
        assert!(transaction_lints(&ws).unwrap().is_empty());
    }

    #[test]
    fn rule_catalog_exposes_both_graph_rules() {
        assert_eq!(transaction_lint_rules().len(), 2);
        assert!(transaction_lint_rules()
            .iter()
            .any(|rule| rule.code == COMMIT_AFTER_DATABASE_CHANGE));
        assert!(transaction_lint_rules()
            .iter()
            .any(|rule| rule.code == DATABASE_WRITE_IN_TRY_STACK));
    }

    /// Two effects on one node, as when a table's field triggers share a node.
    /// Both writes must reach the try-stack lint.
    #[test]
    fn two_effects_on_one_node_are_kept() {
        let effect = |is_try_function: bool, line: u32, label: &str| ProcedureEffects {
            node: NodeId(7),
            ambiguous_caller: false,
            ignored_commit_edge: None,
            file: Cow::Owned(PathBuf::from("Try.al")),
            declaration_range: Range::default(),
            reportable: true,
            is_try_function,
            writes: Cow::Owned(vec![EffectSite {
                range: SourceRange {
                    start_line: line,
                    start_character: 4,
                    end_line: line,
                    end_character: 12,
                },
                byte_start: line as usize,
                label: label.to_string(),
            }]),
            commits: Cow::Owned(Vec::new()),
            subscriber_target: None,
        };
        let effects = [
            effect(true, 1, "database write Rec.Insert()"),
            effect(false, 2, "database write Rec.Modify()"),
        ];

        let lines: Vec<u32> = lint_effects(&effects.iter().collect::<Vec<_>>(), &CallGraph::new())
            .iter()
            .filter(|diagnostic| diagnostic.code == DATABASE_WRITE_IN_TRY_STACK)
            .map(|diagnostic| diagnostic.range.start.line)
            .collect();
        assert_eq!(lines, [1, 2]);
    }

    /// A caller with every variable its body variants below use, so the
    /// variants differ only inside the body.
    pub(crate) fn reuse_caller(body: &str) -> String {
        format!(
            r#"codeunit 50100 "Caller"
{{
    procedure Start()
    var
        Customer: Record Customer;
        Helper: Codeunit "Helper";
        Writer: Codeunit "Dependency Writer";
    begin
{body}
    end;
}}"#
        )
    }

    pub(crate) fn reuse_helper(run: &str) -> String {
        format!(
            r#"codeunit 50101 "Helper"
{{
    {run}
    begin
    end;

    procedure Other()
    begin
        Commit();
    end;
}}"#
        )
    }

    /// The call graph, insight graph and transaction findings of `ws`, with
    /// node ids replaced by node descriptions so two workspaces compare.
    pub(crate) fn graph_and_findings(ws: &Workspace) -> (Vec<String>, Vec<String>, Vec<String>) {
        let (insight, call_graph) = ws.get_or_build_call_graph().unwrap();
        let calls = call_graph.as_ref().unwrap().sorted_description(&insight);
        let nodes = insight.sorted_description();
        drop(call_graph);
        let findings = transaction_lints(ws)
            .unwrap()
            .iter()
            .map(|finding| format!("{finding:?}"))
            .collect();
        (calls, nodes, findings)
    }

    fn reuse_workspace(caller: &str, helper: &str) -> (Workspace, tempfile::TempDir) {
        let ws = Workspace::new();
        let package = install_dependency_source_package(
            &ws,
            &[("src/DependencyWriter.al", DEPENDENCY_WRITER)],
        );
        open_and_index(
            &ws,
            &url::Url::parse("file:///proj/Caller.al").unwrap(),
            caller,
        );
        open_and_index(
            &ws,
            &url::Url::parse("file:///proj/Helper.al").unwrap(),
            helper,
        );
        (ws, package)
    }

    /// After each body edit the build reuses the kept one, leaves the symbol
    /// index and its composed views alone, and gives the graphs and findings
    /// a build from nothing gives for the same text.
    #[test]
    fn body_edits_reuse_the_kept_build_and_match_a_fresh_build() {
        let helper = reuse_helper("procedure Run()");
        let (ws, _package) = reuse_workspace(&reuse_caller("        Helper.Run();"), &helper);
        drop(graph_and_findings(&ws));
        let caller = url::Url::parse("file:///proj/Caller.al").unwrap();
        let bodies = [
            // A call added, to a dependency procedure that writes.
            "        Helper.Run();\n        Writer.WriteCustomer();",
            // A call removed.
            "        Writer.WriteCustomer();",
            // The call target changed, to a procedure that commits.
            "        Helper.Other();",
            // A commit after a write.
            "        Customer.Modify();\n        Helper.Other();\n        Commit();",
        ];
        for (step, body) in bodies.into_iter().enumerate() {
            let text = reuse_caller(body);
            open_and_index(&ws, &caller, &text);
            drop(
                ws.symbols
                    .get_composed_cached(ObjectKind::Codeunit, "Helper"),
            );
            let generation = ws.symbols.generation();
            let reused = ws.call_graph_reuse_counts().0;
            let edited = graph_and_findings(&ws);
            assert_eq!(ws.call_graph_reuse_counts().0, reused + 1, "step {step}");
            assert_eq!(ws.symbols.generation(), generation, "step {step}");
            assert!(!ws.symbols.is_composed_cache_empty(), "step {step}");

            let (fresh, _fresh_package) = reuse_workspace(&text, &helper);
            assert_eq!(edited, graph_and_findings(&fresh), "step {step}");
        }
        assert!(
            ws.call_graph_reuse_counts().1 > 0,
            "no summary pass was replayed"
        );
    }

    /// Edits that keep the procedure names but change a declaration take a
    /// full build, and give what a build from nothing gives.
    #[test]
    fn declaration_edits_with_the_same_procedure_names_take_a_full_build() {
        let caller = reuse_caller("        Helper.Run();");
        let (ws, _package) = reuse_workspace(&caller, &reuse_helper("procedure Run()"));
        drop(graph_and_findings(&ws));
        let helper = url::Url::parse("file:///proj/Helper.al").unwrap();
        for run in [
            "procedure Run(Value: Integer)",
            "local procedure Run(Value: Integer)",
            "[IntegrationEvent(false, false)]\n    local procedure Run(Value: Integer)",
        ] {
            let text = reuse_helper(run);
            open_and_index(&ws, &helper, &text);
            let reused = ws.call_graph_reuse_counts().0;
            let edited = graph_and_findings(&ws);
            assert_eq!(ws.call_graph_reuse_counts().0, reused, "{run}");
            let (fresh, _fresh_package) = reuse_workspace(&caller, &text);
            assert_eq!(edited, graph_and_findings(&fresh), "{run}");
        }
    }

    pub(crate) fn reuse_table(validate: &str) -> String {
        format!(
            r#"table 50102 "Reuse Table"
{{
    fields
    {{
        field(1; "Code"; Code[20])
        {{
            trigger OnValidate()
            var
                Helper: Codeunit "Helper";
            begin
{validate}
            end;
        }}
    }}
}}"#
        )
    }

    pub(crate) fn reuse_page(validate: &str) -> String {
        format!(
            r#"page 50103 "Reuse Page"
{{
    SourceTable = "Reuse Table";

    layout
    {{
        area(Content)
        {{
            field(CodeField; Rec."Code")
            {{
                trigger OnValidate()
                var
                    Helper: Codeunit "Helper";
                begin
{validate}
                end;
            }}
        }}
    }}
}}"#
        )
    }

    fn reuse_workspace_of(files: &[(&str, String)]) -> (Workspace, tempfile::TempDir) {
        let ws = Workspace::new();
        let package = install_dependency_source_package(
            &ws,
            &[("src/DependencyWriter.al", DEPENDENCY_WRITER)],
        );
        for (name, text) in files {
            open_and_index(
                &ws,
                &url::Url::parse(&format!("file:///proj/{name}.al")).unwrap(),
                text,
            );
        }
        (ws, package)
    }

    /// Each kind of edit, made to a workspace that has built its graph, gives
    /// the graphs and findings a build from nothing gives for the same files,
    /// whether the build reuses the kept one or not.
    #[test]
    fn every_kind_of_edit_matches_a_fresh_build() {
        let base = || -> Vec<(&'static str, String)> {
            vec![
                ("Caller", reuse_caller("        Helper.Run();")),
                ("Helper", reuse_helper("procedure Run()")),
                ("Table", reuse_table("                Helper.Run();")),
                ("Page", reuse_page("                    Helper.Run();")),
            ]
        };
        let caller_with_helper_type = |helper_type: &str| {
            format!(
                r#"codeunit 50100 "Caller"
{{
    procedure Start()
    var
        Customer: Record Customer;
        Helper: Codeunit {helper_type};
        Writer: Codeunit "Dependency Writer";
    begin
        Helper.Run();
    end;
}}"#
            )
        };
        // Each case with the number of reused builds its edit gives: 1 for an
        // edit inside bodies, 0 for an edit to a declaration.
        type Case = (&'static str, u64, Vec<(&'static str, String)>);
        let cases: Vec<Case> = vec![
            (
                "two files edited before one build",
                1,
                vec![
                    (
                        "Caller",
                        reuse_caller("        Helper.Run();\n        Writer.WriteCustomer();"),
                    ),
                    ("Table", reuse_table("                Commit();")),
                ],
            ),
            (
                "a variable type change",
                1,
                vec![("Caller", caller_with_helper_type("\"Dependency Writer\""))],
            ),
            (
                "a table trigger body",
                1,
                vec![(
                    "Table",
                    reuse_table("                Rec.Modify();\n                Helper.Other();"),
                )],
            ),
            (
                "a page field trigger body",
                1,
                vec![(
                    "Page",
                    reuse_page("                    Rec.Modify();\n                    Commit();"),
                )],
            ),
            (
                "a preprocessor branch edited in a body",
                1,
                vec![(
                    "Caller",
                    reuse_caller("#if not CLEAN\n        Helper.Other();\n#else\n        Helper.Run();\n#endif"),
                )],
            ),
            (
                "an attribute change",
                0,
                vec![("Helper", reuse_helper("[TryFunction]\n    procedure Run()"))],
            ),
            (
                "a procedure added",
                0,
                vec![(
                    "Helper",
                    reuse_helper("procedure Added()\n    begin\n        Commit();\n    end;\n\n    procedure Run()"),
                )],
            ),
            (
                "a procedure removed",
                0,
                vec![(
                    "Helper",
                    r#"codeunit 50101 "Helper"
{
    procedure Run()
    begin
    end;
}"#
                    .to_string(),
                )],
            ),
            (
                "a signature change",
                0,
                vec![("Helper", reuse_helper("procedure Run(Value: Integer)"))],
            ),
        ];
        for (case, reuses, edits) in cases {
            let (ws, _package) = reuse_workspace_of(&base());
            drop(graph_and_findings(&ws));
            let mut files = base();
            for (name, text) in &edits {
                open_and_index(
                    &ws,
                    &url::Url::parse(&format!("file:///proj/{name}.al")).unwrap(),
                    text,
                );
                for file in files.iter_mut().filter(|file| file.0 == *name) {
                    file.1 = text.clone();
                }
            }
            let reused = ws.call_graph_reuse_counts().0;
            let edited = graph_and_findings(&ws);
            assert_eq!(ws.call_graph_reuse_counts().0, reused + reuses, "{case}");
            let (fresh, _fresh_package) = reuse_workspace_of(&files);
            assert_eq!(edited, graph_and_findings(&fresh), "{case}");
        }
    }

    /// The text typed into the body of `Caller` one character at a time, as
    /// the states an editor sends. The middle states hold an open string and
    /// an open parenthesis, which do not parse.
    fn typed_states() -> Vec<String> {
        let typed = "Message('ab');";
        (1..=typed.len())
            .map(|end| reuse_caller(&format!("        Helper.Run();\n        {}", &typed[..end])))
            .collect()
    }

    /// A build after each typed character reuses the kept build, also while
    /// the string or the parenthesis is open: the procedure set and the
    /// declarations of the file stay the same in every state.
    #[test]
    fn typed_body_edit_with_a_build_after_each_character() {
        let (ws, _package) = reuse_workspace_of(&[
            ("Caller", reuse_caller("        Helper.Run();")),
            ("Helper", reuse_helper("procedure Run()")),
        ]);
        drop(graph_and_findings(&ws));
        let caller = url::Url::parse("file:///proj/Caller.al").unwrap();
        let mut outcomes = Vec::new();
        let mut last = None;
        for text in typed_states() {
            open_and_index(&ws, &caller, &text);
            let reused = ws.call_graph_reuse_counts().0;
            last = Some(graph_and_findings(&ws));
            outcomes.push(ws.call_graph_reuse_counts().0 > reused);
        }
        assert_eq!(outcomes, vec![true; typed_states().len()]);
        let (fresh, _fresh_package) = reuse_workspace_of(&[
            ("Caller", typed_states().pop().unwrap()),
            ("Helper", reuse_helper("procedure Run()")),
        ]);
        assert_eq!(last.unwrap(), graph_and_findings(&fresh));
    }

    /// Every typed character indexed, then one build at the end, which reuses
    /// the kept build.
    #[test]
    fn typed_body_edit_with_one_build_at_the_end() {
        let (ws, _package) = reuse_workspace_of(&[
            ("Caller", reuse_caller("        Helper.Run();")),
            ("Helper", reuse_helper("procedure Run()")),
        ]);
        drop(graph_and_findings(&ws));
        let caller = url::Url::parse("file:///proj/Caller.al").unwrap();
        for text in typed_states() {
            open_and_index(&ws, &caller, &text);
        }
        let reused = ws.call_graph_reuse_counts().0;
        let edited = graph_and_findings(&ws);
        assert_eq!(ws.call_graph_reuse_counts().0, reused + 1);
        let (fresh, _fresh_package) = reuse_workspace_of(&[
            ("Caller", typed_states().pop().unwrap()),
            ("Helper", reuse_helper("procedure Run()")),
        ]);
        assert_eq!(edited, graph_and_findings(&fresh));
    }

    /// A change to `preprocessorSymbols` in app.json reparses files whose text
    /// did not change. The build after it gives what a build from nothing
    /// gives with the new symbols.
    #[test]
    fn a_preprocessor_symbol_change_in_app_json_matches_a_fresh_build() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let app_json = |symbols: &str| {
            format!(
                r#"{{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":{symbols}}}"#
            )
        };
        std::fs::write(root.join("app.json"), app_json("[]")).unwrap();
        std::fs::write(
            root.join("src/Caller.Codeunit.al"),
            r#"codeunit 50100 "Caller"
{
    procedure Start()
    var
        Buffer: Record "Reuse Table";
        Helper: Codeunit "Helper";
    begin
        Buffer.Modify();
#if CLEAN24
        Helper.Other();
#else
        Helper.Run();
#endif
    end;
}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("src/Helper.Codeunit.al"),
            reuse_helper("procedure Run()"),
        )
        .unwrap();
        std::fs::write(
            root.join("src/Table.Table.al"),
            reuse_table("                Helper.Run();"),
        )
        .unwrap();
        let scanned = || {
            let ws = Workspace::new();
            al_workspace::refresh_workspace_files(&ws, root).unwrap();
            ws
        };

        let ws = scanned();
        let before = graph_and_findings(&ws);
        std::fs::write(root.join("app.json"), app_json(r#"["CLEAN24"]"#)).unwrap();
        let delta = al_workspace::refresh_workspace_files(&ws, root).unwrap();
        assert!(
            !delta.changed.is_empty(),
            "the symbol change reparses files"
        );
        let edited = graph_and_findings(&ws);
        assert_ne!(edited, before, "the active branch changed");
        assert_eq!(edited, graph_and_findings(&scanned()));
    }

    /// A full build reads the workspace entries it writes, so a second full
    /// build in the same workspace gives what the first one gives.
    #[test]
    fn a_full_build_does_not_read_the_entries_of_the_build_before() {
        let caller = reuse_caller("        Helper.Run();");
        let helper = reuse_helper("procedure Run()");
        let (first, _first_package) = reuse_workspace(&caller, &helper);
        let once = graph_and_findings(&first);
        first.invalidate_insight_graph();
        assert_eq!(graph_and_findings(&first), once);

        // A procedure removed from the file is not kept as a node.
        let (ws, _package) = reuse_workspace(&caller, &helper);
        drop(graph_and_findings(&ws));
        let without_other = r#"codeunit 50101 "Helper"
{
    procedure Run()
    begin
    end;
}"#;
        open_and_index(
            &ws,
            &url::Url::parse("file:///proj/Helper.al").unwrap(),
            without_other,
        );
        let (fresh, _fresh_package) = reuse_workspace(&caller, without_other);
        assert_eq!(graph_and_findings(&ws), graph_and_findings(&fresh));
    }
}
