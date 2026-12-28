//! The call edges of one workspace object, resolved once and added to any
//! graph of the same insight graph.
//!
//! Resolving an object's calls reads its declaration, the symbol index, the
//! insight graph and the subscription edges of the graph it adds to, and
//! adds only edges that leave the object's own nodes. So the edges are a
//! function of the object's parse, its index entry, the symbol index and the
//! insight graph. [`object_call_rows`] keeps them per procedure, in the
//! order the walk adds them. [`populate_call_edges_from_rows`] and
//! [`resolve_all_call_edges_from_rows`] add them to a graph with the
//! resolution state checks of [`populate_workspace_call_edges`] and
//! [`resolve_all_workspace_call_edges`], so the graph they make is that
//! one, edge order included.

use super::*;
use crate::index::CallEdge;
use al_syntax::IdentifierText;

/// One callable member of an object, as its object's walk meets it.
#[derive(Debug)]
struct ProcedureRow {
    /// The member's node, or its name when the insight graph has none.
    node: Result<NodeId, String>,
    /// The edges resolving it adds, empty on the second and later rows of a
    /// node: the walks resolve a node once.
    edges: Box<[CallEdge]>,
}

#[derive(Debug)]
enum ObjectBody {
    /// The kind string of the index entry names no object kind.
    UnknownKind(String),
    Members {
        kind: ObjectKind,
        procedures: Vec<ProcedureRow>,
        /// The edges of the calls in the section heads.
        heads: Box<[CallEdge]>,
    },
}

/// The call edges of one indexed object of a workspace file.
#[derive(Debug)]
pub struct ObjectCallRows {
    path: PathBuf,
    name: String,
    /// [`fanout_score`] of the object's declaration.
    score: usize,
    body: ObjectBody,
}

impl ObjectCallRows {
    /// Heap bytes held, without allocator overhead.
    pub fn heap_bytes(&self) -> usize {
        let edge = std::mem::size_of::<CallEdge>();
        let body = match &self.body {
            ObjectBody::UnknownKind(kind) => kind.capacity(),
            ObjectBody::Members {
                procedures, heads, ..
            } => {
                procedures.capacity() * std::mem::size_of::<ProcedureRow>()
                    + procedures
                        .iter()
                        .map(|row| {
                            row.edges.len() * edge
                                + row.node.as_ref().err().map_or(0, String::capacity)
                        })
                        .sum::<usize>()
                    + heads.len() * edge
            }
        };
        self.path.capacity() + self.name.capacity() + body
    }

    fn members(&self) -> Result<(ObjectKind, &[ProcedureRow], &[CallEdge]), SourceGraphError> {
        match &self.body {
            ObjectBody::UnknownKind(kind) => Err(SourceGraphError::InvalidObjectKind {
                path: self.path.clone(),
                kind: kind.clone(),
            }),
            ObjectBody::Members {
                kind,
                procedures,
                heads,
            } => Ok((*kind, procedures, heads)),
        }
    }

    fn node(&self, kind: ObjectKind, row: &ProcedureRow) -> Result<NodeId, SourceGraphError> {
        row.node
            .as_ref()
            .copied()
            .map_err(|member| SourceGraphError::MissingCallableNode {
                path: self.path.clone(),
                kind,
                object: self.name.clone(),
                member: member.clone(),
            })
    }
}

/// The graph [`object_call_rows`] resolves into: the subscription edges of
/// one insight graph, which resolving reads, and nothing else.
pub struct CallRowSink(CallGraph);

impl CallRowSink {
    pub fn new(insight: &InsightGraph) -> Self {
        Self(CallGraph::edge_sink(insight))
    }
}

/// The call edges of the object `info` of the file at `path`, whose parse is
/// `entry`, against `symbols` and `insight`. `sink` must come from
/// `insight`.
pub fn object_call_rows(
    path: &Path,
    info: &al_source::file_index::CachedObjectInfo,
    entry: &(String, tree_sitter::Tree),
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    sink: &mut CallRowSink,
) -> ObjectCallRows {
    object_call_rows_with_index(None, path, info, entry, symbols, insight, sink)
}

/// As [`object_call_rows`], applying the owning app's implicit-with setting
/// and conditional compilation symbols when the file index is available.
pub fn object_call_rows_with_index(
    index: Option<&FileIndex>,
    path: &Path,
    info: &al_source::file_index::CachedObjectInfo,
    entry: &(String, tree_sitter::Tree),
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    sink: &mut CallRowSink,
) -> ObjectCallRows {
    let (source, tree) = (entry.0.as_str(), &entry.1);
    let node = object_node(tree, info);
    let mut score = 0;
    count_call_suffixes(node, &mut score);
    let body = match indexed_object_kind(path, info) {
        Err(_) => ObjectBody::UnknownKind(info.kind.clone()),
        Ok(kind) => {
            let declarations = procedures_by_name(node, source.as_bytes());
            let scope =
                ObjectScope::from_tree(node, tree, source, index.map(|index| (index, path)));
            let mut resolved = std::collections::HashSet::new();
            let procedures = collect_procedure_names_from_tree(node, source.as_bytes())
                .into_iter()
                .map(
                    |name| match callable_node_id(insight, kind, &info.name, &name) {
                        None => ProcedureRow {
                            node: Err(name),
                            edges: Box::default(),
                        },
                        Some(id) if !resolved.insert(id) => ProcedureRow {
                            node: Ok(id),
                            edges: Box::default(),
                        },
                        Some(id) => ProcedureRow {
                            node: Ok(id),
                            edges: sink.0.capture_edges(|graph| {
                                populate_call_edges_from_nodes(
                                    declarations
                                        .get(&name.identifier_key())
                                        .map_or(&[], Vec::as_slice),
                                    &scope,
                                    kind,
                                    &info.name,
                                    &name,
                                    symbols,
                                    insight,
                                    graph,
                                );
                            }),
                        },
                    },
                )
                .collect();
            let heads = sink.0.capture_edges(|graph| {
                resolve_object_head_calls(
                    &ProcedureCalls::from_object_heads(&scope),
                    kind,
                    &info.name,
                    symbols,
                    insight,
                    graph,
                );
            });
            ObjectBody::Members {
                kind,
                procedures,
                heads,
            }
        }
    };
    ObjectCallRows {
        path: path.to_path_buf(),
        name: info.name.clone(),
        score,
        body,
    }
}

fn add_edges(call_graph: &mut CallGraph, edges: &[CallEdge]) {
    for edge in edges {
        call_graph.insert_edge(edge.clone());
    }
}

/// [`populate_workspace_call_edges`] from the rows of every indexed object,
/// in the order [`indexed_objects`] lists the objects.
pub fn populate_call_edges_from_rows<'a>(
    objects: impl IntoIterator<Item = &'a ObjectCallRows>,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    let objects: Vec<&ObjectCallRows> = objects.into_iter().collect();
    if objects.is_empty() {
        return Ok(0);
    }
    let threshold = tier1_threshold_of(objects.iter().map(|object| object.score).collect());
    let mut resolved = 0;
    for object in objects {
        if object.score < threshold {
            continue;
        }
        let (kind, procedures, heads) = object.members()?;
        for row in procedures {
            let id = object.node(kind, row)?;
            if call_graph.resolution_state(id) == EdgeResolutionState::Unresolved {
                call_graph.set_resolution_state(id, EdgeResolutionState::Resolving);
                add_edges(call_graph, &row.edges);
                call_graph.set_resolution_state(id, EdgeResolutionState::Resolved);
                resolved += 1;
            }
        }
        add_edges(call_graph, heads);
    }
    Ok(resolved)
}

/// [`resolve_all_workspace_call_edges`] from the rows of every indexed
/// object, in the order [`indexed_objects`] lists the objects.
pub fn resolve_all_call_edges_from_rows<'a>(
    objects: impl IntoIterator<Item = &'a ObjectCallRows>,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    resolve_all_call_edges_from_rows_until(objects, call_graph, &|| false)
}

/// [`resolve_all_call_edges_from_rows`] that returns
/// [`SourceGraphError::Cancelled`] when `stop` answers true before an object.
/// The graph then holds part of the edges, so the caller drops it.
pub fn resolve_all_call_edges_from_rows_until<'a>(
    objects: impl IntoIterator<Item = &'a ObjectCallRows>,
    call_graph: &mut CallGraph,
    stop: &dyn Fn() -> bool,
) -> Result<usize, SourceGraphError> {
    let mut resolved = 0;
    for object in objects {
        if stop() {
            return Err(SourceGraphError::Cancelled);
        }
        call_graph.note_object_walked();
        let (kind, procedures, heads) = object.members()?;
        for row in procedures {
            let id = object.node(kind, row)?;
            if call_graph.resolution_state(id) != EdgeResolutionState::Resolved {
                add_edges(call_graph, &row.edges);
                call_graph.set_resolution_state(id, EdgeResolutionState::Resolved);
                resolved += 1;
            }
        }
        add_edges(call_graph, heads);
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each node's outgoing and incoming edges in insert order, and each
    /// node's resolution state.
    fn ordered(graph: &CallGraph) -> Vec<String> {
        let mut ids: Vec<NodeId> = graph.node_ids().collect();
        ids.sort_by_key(|id| id.0);
        ids.iter()
            .map(|id| {
                format!(
                    "{id:?} {:?} out {:?} in {:?}",
                    graph.resolution_state(*id),
                    graph
                        .callees_of(*id)
                        .iter()
                        .map(|edge| (edge.to, edge.kind.clone()))
                        .collect::<Vec<_>>(),
                    graph
                        .callers_of(*id)
                        .iter()
                        .map(|edge| (edge.from, edge.kind.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    const FILES: &[(&str, &str)] = &[
        (
            "/ws/Caller.al",
            r#"codeunit 50100 "Caller"
{
    procedure Start()
    var
        Customer: Record Customer;
        Helper: Codeunit "Helper";
        Impl: Interface "IWork";
    begin
        Customer.Modify(true);
        Customer.Insert();
        Helper.Run();
        Helper.Run();
        Helper.Raise();
        Impl.Work();
        Codeunit.Run(Codeunit::"Helper");
        Local();
    end;

    local procedure Local()
    begin
        Start();
    end;

    procedure Local()
    begin
        Helper.Run();
    end;
}"#,
        ),
        (
            "/ws/Helper.al",
            r#"codeunit 50101 "Helper" implements "IWork"
{
    trigger OnRun()
    begin
        Run();
    end;

    procedure Run()
    begin
    end;

    procedure Work()
    begin
    end;

    procedure Raise()
    begin
        OnDone();
    end;

    [IntegrationEvent(false, false)]
    procedure OnDone()
    begin
    end;
}

codeunit 50102 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Helper", 'OnDone', '', false, false)]
    local procedure HandleDone()
    var
        Customer: Record Customer;
    begin
        Customer.Delete(true);
    end;
}"#,
        ),
        (
            "/ws/IWork.al",
            "interface \"IWork\"\n{\n    procedure Work();\n}",
        ),
        (
            "/ws/Customer.al",
            r#"table 50103 Customer
{
    fields
    {
        field(1; "No."; Code[20])
        {
            trigger OnValidate()
            begin
                Modify();
            end;
        }
    }

    trigger OnInsert()
    begin
    end;

    trigger OnModify()
    begin
    end;

    trigger OnDelete()
    begin
    end;

    procedure SaveValue() begin end;
}"#,
        ),
        (
            "/ws/CustomerCard.al",
            r#"page 50104 "Customer Card"
{
    SourceTable = Customer;

    layout
    {
        area(Content)
        {
            field(Name; Format(Rec."No."))
            {
                trigger OnValidate()
                var
                    Helper: Codeunit "Helper";
                begin
                    Helper.Run();
                    Rec.Modify();
                    SaveValue();
                end;
            }
        }
    }
}"#,
        ),
    ];

    fn corpus() -> (FileIndex, SymbolIndex, InsightGraph) {
        let index = FileIndex::new();
        for (path, text) in FILES {
            index.add_file(PathBuf::from(path), text.to_string());
        }
        let symbols = SymbolIndex::new();
        let objects = collect_workspace_objects(&index).unwrap();
        write_workspace_entries(&symbols, &objects);
        let mut insight = InsightGraph::new();
        insight.build_from_index(&symbols);
        add_workspace_object_nodes(&objects, &mut insight);
        (index, symbols, insight)
    }

    fn rows_of(
        index: &FileIndex,
        symbols: &SymbolIndex,
        insight: &InsightGraph,
    ) -> Vec<ObjectCallRows> {
        let mut sink = CallRowSink::new(insight);
        indexed_objects(index)
            .into_iter()
            .map(|(path, info)| {
                let entry = index.cached_parse_entry(&path).unwrap();
                object_call_rows_with_index(
                    Some(index),
                    &path,
                    &info,
                    &entry,
                    symbols,
                    insight,
                    &mut sink,
                )
            })
            .collect()
    }

    /// The graphs the rows make equal the graphs the tree walks make, edge
    /// order and resolution states included, for the eager walk, the
    /// complete walk, and the complete walk after the eager one.
    #[test]
    fn rows_make_the_graphs_the_tree_walks_make() {
        let (index, symbols, insight) = corpus();
        let rows = rows_of(&index, &symbols, &insight);

        let mut walked = CallGraph::build_from_insight(&insight);
        let walked_count =
            populate_workspace_call_edges(&index, &symbols, &insight, &mut walked).unwrap();
        let mut replayed = CallGraph::build_from_insight(&insight);
        let replayed_count = populate_call_edges_from_rows(&rows, &mut replayed).unwrap();
        assert!(walked.edge_count() > 10, "the corpus resolves calls");
        assert_eq!(ordered(&replayed), ordered(&walked), "eager walk");
        assert_eq!(replayed_count, walked_count);

        let walked_count =
            resolve_all_workspace_call_edges(&index, &symbols, &insight, &mut walked).unwrap();
        let replayed_count = resolve_all_call_edges_from_rows(&rows, &mut replayed).unwrap();
        assert_eq!(ordered(&replayed), ordered(&walked), "complete after eager");
        assert_eq!(replayed_count, walked_count);
        assert_eq!(replayed.objects_walked(), walked.objects_walked());

        let mut walked = CallGraph::build_from_insight(&insight);
        resolve_all_workspace_call_edges(&index, &symbols, &insight, &mut walked).unwrap();
        let mut replayed = CallGraph::build_from_insight(&insight);
        resolve_all_call_edges_from_rows(&rows, &mut replayed).unwrap();
        assert_eq!(ordered(&replayed), ordered(&walked), "complete walk");
    }

    /// A member the insight graph lacks fails both ways with the same error.
    #[test]
    fn a_member_without_a_node_fails_as_the_tree_walk_does() {
        let (index, symbols, _) = corpus();
        let empty = InsightGraph::new();
        let rows = rows_of(&index, &symbols, &empty);
        let walked = resolve_all_workspace_call_edges(
            &index,
            &symbols,
            &empty,
            &mut CallGraph::build_from_insight(&empty),
        )
        .unwrap_err();
        let replayed =
            resolve_all_call_edges_from_rows(&rows, &mut CallGraph::build_from_insight(&empty))
                .unwrap_err();
        assert_eq!(format!("{replayed}"), format!("{walked}"));
    }
}
