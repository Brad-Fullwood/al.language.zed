//! Summaries of parsed AL files: what the call graph and transaction lint
//! read from a tree, kept without the tree.
//!
//! A tree-sitter tree cannot be written to disk and costs about twenty times
//! its source in memory. Dependency packages embed thousands of files whose
//! trees were held only so that the graph build could walk them once. A
//! [`SourceFileSummary`] holds the result of that walk instead, and the graph
//! functions in this module build from it with the same resolver the tree
//! path uses, so both paths give the same graph.

use super::*;
use al_syntax::binding::RecordScope;
use al_syntax::IdentifierText;

/// What the graph and transaction lint read from one parsed source file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceFileSummary {
    /// Where the file came from, for example its path inside a package archive.
    pub archive_path: String,
    /// Every object the file declares, in document order.
    pub objects: Box<[ObjectSummary]>,
}

/// One object declaration of a summarized file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObjectSummary {
    /// The declaration keyword as the grammar reports it, for example `codeunit`.
    pub kind: CompactString,
    pub id: Option<i64>,
    /// The object name with its original casing.
    pub name: CompactString,
    /// Where the declaration starts in the file, which orders objects the
    /// same way the tree path does.
    pub start_byte: usize,
    /// How many call suffixes the declaration holds: its fanout score for
    /// eager edge resolution.
    pub call_suffixes: usize,
    /// Every procedure and trigger, in registration order.
    pub procedures: Box<[ProcedureDecl]>,
    /// Lowercase procedure name to the calls of every declaration of that
    /// name, in document order: each field's `OnValidate`, each overload.
    pub calls: SortedMap<CompactString, Box<[ProcedureCalls]>>,
    /// The calls in the section heads of the object (page `field(...; Expr)`,
    /// report `column(...; Expr)`) and in its expression properties. The
    /// object is their caller.
    #[serde(default)]
    pub head_calls: ProcedureCalls,
    /// The effects of every procedure and trigger of this object, in the
    /// order [`node_effect_sites`] finds them. Transaction lint credits them
    /// to this object.
    pub effects: Box<[ProcedureEffectSites]>,
    /// The tables that only the source of this object names.
    pub table_references: Box<[TableReference]>,
}

impl SourceFileSummary {
    /// Summarize a parsed file. `tree` must be the parse of `source`.
    pub fn from_tree(
        archive_path: impl Into<String>,
        tree: &tree_sitter::Tree,
        source: &str,
    ) -> Self {
        Self::from_tree_with_symbols(archive_path, tree, source, &[])
    }

    /// Evaluate conditional implicit-with directives with the same package
    /// symbols used to parse this source.
    pub fn from_tree_with_symbols(
        archive_path: impl Into<String>,
        tree: &tree_sitter::Tree,
        source: &str,
        symbols: &[String],
    ) -> Self {
        let bytes = source.as_bytes();
        let objects = al_source::file_index::collect_object_declarations(tree, source)
            .into_iter()
            .map(|info| {
                let node = object_node(tree, &info);
                let mut call_suffixes = 0;
                count_call_suffixes(node, &mut call_suffixes);
                let procedures = procedure_decls_in_node(node, bytes);
                let mut calls = Vec::new();
                let scope =
                    ObjectScope::with_settings(node, tree, source, || Arc::from(symbols), || true);
                let mut declarations = procedures_by_name(node, bytes);
                for decl in &procedures {
                    let key = decl.name.as_str().identifier_key();
                    let Some(nodes) = declarations.remove(&key) else {
                        continue;
                    };
                    let declared: Box<[ProcedureCalls]> = nodes
                        .into_iter()
                        .map(|proc_node| ProcedureCalls::from_node(proc_node, &scope))
                        .collect();
                    calls.push((CompactString::from(key), declared));
                }
                ObjectSummary {
                    kind: info.kind.into(),
                    id: info.id,
                    name: info.name.into(),
                    start_byte: info.range.start_byte,
                    call_suffixes,
                    procedures: procedures.into_boxed_slice(),
                    calls: calls.into_iter().collect(),
                    head_calls: ProcedureCalls::from_object_heads(&scope),
                    effects: node_effect_sites(node, tree, source).into_boxed_slice(),
                    table_references: table_references_in_node(node, bytes).into_boxed_slice(),
                }
            })
            .collect();
        Self {
            archive_path: archive_path.into(),
            objects,
        }
    }

    /// Bytes this summary owns: struct sizes and the heap bytes of its strings
    /// and slices. Allocator overhead per allocation is not counted.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        fn vec<T>(items: &[T]) -> usize {
            std::mem::size_of_val(items)
        }
        fn pairs(pairs: &[(String, String)]) -> usize {
            vec(pairs)
                + pairs
                    .iter()
                    .map(|(a, b)| a.capacity() + b.capacity())
                    .sum::<usize>()
        }
        // A name of up to 24 bytes is held inline and owns no heap bytes.
        fn name(name: &CompactString) -> usize {
            if name.is_heap_allocated() {
                name.capacity()
            } else {
                0
            }
        }
        fn names<V>(map: &SortedMap<CompactString, V>) -> usize {
            std::mem::size_of_val(map.entries()) + map.keys().map(name).sum::<usize>()
        }
        fn name_pairs(map: &SortedMap<CompactString, CompactString>) -> usize {
            names(map) + map.iter().map(|(_, value)| name(value)).sum::<usize>()
        }
        fn site(site: &CallSite) -> usize {
            match site {
                CallSite::BareCall { name: called } => name(called),
                CallSite::MemberCall { object, method } => name(object) + name(method),
                CallSite::RecordOp { variable, .. } => name(variable),
                CallSite::CodeunitRun { target } => name(target),
            }
        }
        fn bare(uses: &BareUses) -> usize {
            vec(&uses.records)
                + uses
                    .records
                    .iter()
                    .map(|record| match record {
                        RecordScope::With(text)
                        | RecordScope::Table(text)
                        | RecordScope::SourceTableOf(text)
                        | RecordScope::Base(text) => text.capacity(),
                    })
                    .sum::<usize>()
                + vec(&uses.names)
                + uses.names.iter().map(|(used, _)| name(used)).sum::<usize>()
        }
        fn calls(calls: &ProcedureCalls) -> usize {
            std::mem::size_of_val(&*calls.call_sites)
                + calls.call_sites.iter().map(site).sum::<usize>()
                + name_pairs(&calls.record_vars)
                + name_pairs(&calls.object_vars)
                + names(&calls.object_var_kinds)
                + names(&calls.member_uses)
                + calls
                    .member_uses
                    .iter()
                    .map(|(_, members)| vec(members) + members.iter().map(name).sum::<usize>())
                    .sum::<usize>()
                + vec(&calls.implicit_calls)
                + vec(&calls.bare_uses)
                + calls.bare_uses.iter().map(bare).sum::<usize>()
        }
        fn effect(effect: &EffectSite) -> usize {
            effect.label.capacity()
        }
        fn procedure_effects(sites: &ProcedureEffectSites) -> usize {
            name(&sites.name)
                + pairs(&sites.attributes)
                + vec(&sites.writes)
                + vec(&sites.commits)
                + sites.writes.iter().map(effect).sum::<usize>()
                + sites.commits.iter().map(effect).sum::<usize>()
        }
        let objects: usize = self
            .objects
            .iter()
            .map(|object| {
                name(&object.kind)
                    + name(&object.name)
                    + vec(&object.procedures)
                    + object
                        .procedures
                        .iter()
                        .map(|decl| {
                            name(&decl.name)
                                + match &decl.role {
                                    ProcedureRole::Subscriber(target) => {
                                        std::mem::size_of_val(&**target)
                                            + target.object.capacity()
                                            + target.event.capacity()
                                    }
                                    _ => 0,
                                }
                        })
                        .sum::<usize>()
                    + names(&object.calls)
                    + object
                        .calls
                        .iter()
                        .map(|(_, declared)| {
                            vec(declared) + declared.iter().map(calls).sum::<usize>()
                        })
                        .sum::<usize>()
                    + calls(&object.head_calls)
                    + vec(&object.effects)
                    + object.effects.iter().map(procedure_effects).sum::<usize>()
                    + vec(&object.table_references)
                    + object
                        .table_references
                        .iter()
                        .map(|reference| name(&reference.table) + name(&reference.within))
                        .sum::<usize>()
            })
            .sum();
        size_of::<Self>() + vec(&self.objects) + self.archive_path.capacity() + objects
    }
}

/// An AL file that exercises every part of [`SourceFileSummary::from_tree`]:
/// several objects in one file, interface dispatch, an event with a
/// subscriber, record triggers, `Codeunit.Run`, an overloaded name, two
/// fields with an `OnValidate` each, a temporary record, database writes and
/// a `Commit()`.
pub const SUMMARY_FIXTURE: &str = include_str!("summary_fixture.al");

/// A fingerprint of the code that summarizes a file: FNV-1a over the JSON of
/// the summary [`SourceFileSummary::from_tree`] makes of [`SUMMARY_FIXTURE`].
///
/// Summaries kept on disk record it, so a build whose summary code gives
/// other output for the fixture does not read summaries an older build
/// wrote. A change the fixture does not exercise leaves it the same.
pub fn summary_builder_fingerprint() -> u64 {
    static FINGERPRINT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FINGERPRINT.get_or_init(|| {
        let parsed = al_syntax::AlParser::parse_quick(SUMMARY_FIXTURE);
        let summary = SourceFileSummary::from_tree("fixture.al", &parsed.tree, SUMMARY_FIXTURE);
        // Serializing plain structs with string map keys does not fail.
        let json = serde_json::to_vec(&summary).unwrap_or_default();
        json.iter().fold(0xcbf29ce484222325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x00000100000001b3)
        })
    })
}

/// A summarized file under the path the graph reports it by.
pub type SummarizedFile<'a> = (&'a Path, &'a SourceFileSummary);

/// Every object of `files`, ordered by path and then by position in the
/// file, which is the order the tree path registers and resolves them in.
fn summarized_objects<'a>(files: &[SummarizedFile<'a>]) -> Vec<(&'a Path, &'a ObjectSummary)> {
    let mut objects: Vec<(&Path, &ObjectSummary)> = files
        .iter()
        .flat_map(|(path, file)| file.objects.iter().map(move |object| (*path, object)))
        .collect();
    objects.sort_by(|a, b| a.0.cmp(b.0).then(a.1.start_byte.cmp(&b.1.start_byte)));
    objects
}

/// [`register_dependency_source_nodes`] for summarized dependency files.
pub fn register_dependency_summary_nodes(
    files: &[SummarizedFile<'_>],
    insight: &mut InsightGraph,
) -> Result<(), SourceGraphError> {
    for (path, object) in summarized_objects(files) {
        let object_kind = declared_object_kind(path, &object.kind)?;
        let object_id = declared_object_id(path, object.id, object_kind)?;
        let object_index = insight.ensure_node(
            NodeKey::Object(object_kind, object.name.as_str().identifier_key()),
            InsightNode::Object {
                kind: object_kind,
                id: object_id,
                name: object.name.to_string(),
                package: "dependency-source".to_string(),
            },
        );
        for decl in &object.procedures {
            register_procedure_decl(decl, object_kind, &object.name, object_index, insight);
        }
    }

    insight.resolve_subscriber_edges();
    Ok(())
}

/// [`populate_workspace_call_edges`] for summarized files: resolve the
/// edges of every procedure in a high-fanout object.
pub fn populate_summary_call_edges(
    files: &[SummarizedFile<'_>],
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    let objects = summarized_objects(files);
    if objects.is_empty() {
        return Ok(0);
    }
    let threshold = tier1_threshold_of(
        objects
            .iter()
            .map(|(_, object)| object.call_suffixes)
            .collect(),
    );
    resolve_summary_objects(
        objects
            .into_iter()
            .filter(|(_, object)| object.call_suffixes >= threshold),
        symbols,
        insight,
        call_graph,
        |state| state == EdgeResolutionState::Unresolved,
    )
}

/// [`resolve_all_workspace_call_edges`] for summarized files: resolve every
/// procedure not yet resolved, whatever its fanout.
pub fn resolve_all_summary_call_edges(
    files: &[SummarizedFile<'_>],
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    resolve_summary_objects(
        summarized_objects(files).into_iter(),
        symbols,
        insight,
        call_graph,
        |state| state != EdgeResolutionState::Resolved,
    )
}

fn resolve_summary_objects<'a>(
    objects: impl Iterator<Item = (&'a Path, &'a ObjectSummary)>,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
    needs_resolution: impl Fn(EdgeResolutionState) -> bool,
) -> Result<usize, SourceGraphError> {
    let mut resolved = 0;
    for (path, object) in objects {
        let object_kind = declared_object_kind(path, &object.kind)?;
        for decl in &object.procedures {
            let proc_id = callable_node_id(insight, object_kind, &object.name, &decl.name)
                .ok_or_else(|| SourceGraphError::MissingCallableNode {
                    path: path.to_path_buf(),
                    kind: object_kind,
                    object: object.name.to_string(),
                    member: decl.name.to_string(),
                })?;
            if !needs_resolution(call_graph.resolution_state(proc_id)) {
                continue;
            }
            call_graph.set_resolution_state(proc_id, EdgeResolutionState::Resolving);
            for calls in object
                .calls
                .get(&decl.name.identifier_key())
                .into_iter()
                .flatten()
            {
                resolve_procedure_calls(
                    calls,
                    object_kind,
                    &object.name,
                    &decl.name,
                    symbols,
                    insight,
                    call_graph,
                );
            }
            call_graph.set_resolution_state(proc_id, EdgeResolutionState::Resolved);
            resolved += 1;
        }
        resolve_object_head_calls(
            &object.head_calls,
            object_kind,
            &object.name,
            symbols,
            insight,
            call_graph,
        );
    }
    Ok(resolved)
}

/// Which dependency procedures a summary pass resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryPass {
    /// [`populate_summary_call_edges`]: the objects at or above the fanout
    /// threshold.
    HighFanout,
    /// [`resolve_all_summary_call_edges`]: every object.
    All,
}

/// The changes one summary pass made to a call graph, with the state of the
/// nodes the pass reads as it found them.
///
/// The pass reads the resolution state of each procedure it may resolve and
/// the outgoing edges of each caller it adds an edge from. Everything else it
/// reads comes from the summaries, the symbol index and the insight graph. On
/// a call graph of the same insight graph, whose read nodes are in the same
/// state, with the same summaries and symbols, the pass makes the same
/// changes, so [`replay_summary_pass`] makes them without resolving again.
#[derive(Debug)]
pub struct SummaryEdges {
    pass: SummaryPass,
    changes: Vec<CallGraphChange>,
    read_nodes: Vec<NodeId>,
    /// The read nodes that had a state or an outgoing edge, with both.
    touched: HashMap<NodeId, (EdgeResolutionState, Vec<(NodeId, EdgeKind)>)>,
}

impl SummaryEdges {
    pub fn pass(&self) -> SummaryPass {
        self.pass
    }

    /// Bytes the recording holds, without allocator overhead.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        self.changes.capacity() * size_of::<CallGraphChange>()
            + self.read_nodes.capacity() * size_of::<NodeId>()
            + self
                .touched
                .values()
                .map(|(_, edges)| {
                    size_of::<(NodeId, (EdgeResolutionState, Vec<(NodeId, EdgeKind)>))>()
                        + edges.capacity() * size_of::<(NodeId, EdgeKind)>()
                })
                .sum::<usize>()
    }
}

fn node_state(
    call_graph: &CallGraph,
    node: NodeId,
) -> Option<(EdgeResolutionState, Vec<(NodeId, EdgeKind)>)> {
    let state = call_graph.resolution_state(node);
    let edges = call_graph.callees_of(node);
    if state == EdgeResolutionState::Unresolved && edges.is_empty() {
        return None;
    }
    Some((
        state,
        edges
            .iter()
            .map(|edge| (edge.to, edge.kind.clone()))
            .collect(),
    ))
}

/// The objects a pass resolves, in the order it resolves them.
fn pass_objects<'a>(
    files: &[SummarizedFile<'a>],
    pass: SummaryPass,
) -> Vec<(&'a Path, &'a ObjectSummary)> {
    let objects = summarized_objects(files);
    match pass {
        SummaryPass::All => objects,
        SummaryPass::HighFanout => {
            if objects.is_empty() {
                return objects;
            }
            let threshold = tier1_threshold_of(
                objects
                    .iter()
                    .map(|(_, object)| object.call_suffixes)
                    .collect(),
            );
            objects
                .into_iter()
                .filter(|(_, object)| object.call_suffixes >= threshold)
                .collect()
        }
    }
}

/// Every procedure node a pass may resolve and every object node it adds a
/// head call edge from.
fn pass_read_nodes(
    objects: &[(&Path, &ObjectSummary)],
    insight: &InsightGraph,
) -> Result<Vec<NodeId>, SourceGraphError> {
    let mut nodes = Vec::new();
    for (path, object) in objects {
        let object_kind = declared_object_kind(path, &object.kind)?;
        for decl in &object.procedures {
            nodes.push(
                callable_node_id(insight, object_kind, &object.name, &decl.name).ok_or_else(
                    || SourceGraphError::MissingCallableNode {
                        path: path.to_path_buf(),
                        kind: object_kind,
                        object: object.name.to_string(),
                        member: decl.name.to_string(),
                    },
                )?,
            );
        }
        if let Some(object_node) = CallGraph::node_id_for(
            insight,
            &NodeKey::Object(object_kind, object.name.as_str().identifier_key()),
        ) {
            nodes.push(object_node);
        }
    }
    nodes.sort_by_key(|node| node.0);
    nodes.dedup();
    Ok(nodes)
}

/// Run `pass` over `files` and record what it changed. The recording is
/// `None` when the pass changed a node outside the ones it was found to read,
/// so a replay could not be checked.
pub fn run_summary_pass_recorded(
    files: &[SummarizedFile<'_>],
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
    pass: SummaryPass,
) -> Result<Option<SummaryEdges>, SourceGraphError> {
    let objects = pass_objects(files, pass);
    let read_nodes = pass_read_nodes(&objects, insight)?;
    let touched = read_nodes
        .iter()
        .filter_map(|node| node_state(call_graph, *node).map(|state| (*node, state)))
        .collect();
    call_graph.start_recording();
    let outcome = match pass {
        SummaryPass::HighFanout => populate_summary_call_edges(files, symbols, insight, call_graph),
        SummaryPass::All => resolve_all_summary_call_edges(files, symbols, insight, call_graph),
    };
    let changes = call_graph.take_recording();
    outcome?;
    let covered = changes.iter().all(|change| {
        let node = match change {
            CallGraphChange::Edge(edge) => edge.from,
            CallGraphChange::State(node, _) => *node,
        };
        read_nodes
            .binary_search_by_key(&node.0, |read| read.0)
            .is_ok()
    });
    Ok(covered.then_some(SummaryEdges {
        pass,
        changes,
        read_nodes,
        touched,
    }))
}

/// Make the changes of `recorded` on `call_graph` when every node the pass
/// reads is in the state the recording found it in. Returns whether it did.
/// `call_graph` must be a graph of the insight graph the recording was made
/// on, with the same summaries and symbol index.
pub fn replay_summary_pass(recorded: &SummaryEdges, call_graph: &mut CallGraph) -> bool {
    let same = recorded
        .read_nodes
        .iter()
        .all(|node| node_state(call_graph, *node).as_ref() == recorded.touched.get(node));
    if same {
        call_graph.apply_changes(&recorded.changes);
    }
    same
}
