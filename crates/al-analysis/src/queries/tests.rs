//! Test discovery query — `al tests`.
//!
//! Uses tree-sitter static analysis to find `[Test]` codeunits and `[Test]` procedures
//! in AL source files. No runtime connection to BC required.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::Serialize;

use al_insight::graph::NodeKey;
use al_insight::index::{CallGraph, NodeId};
use al_symbols::ObjectKind;
use al_workspace::Workspace;

#[derive(Debug, thiserror::Error)]
pub enum TestQueryError {
    #[error(transparent)]
    Workspace(#[from] super::WorkspaceQueryError),
    #[error(transparent)]
    CallGraph(#[from] al_workspace::CallGraphBuildError),
    #[error(transparent)]
    SourceGraph(#[from] al_insight::calls::SourceGraphError),
    #[error("indexed AL file '{}' has no coherent cached source/tree pair", path.display())]
    MissingCachedParse { path: PathBuf },
    #[error("indexed AL file '{}' has no object declaration", path.display())]
    MissingObjectDeclaration { path: PathBuf },
    #[error("test object '{}' has no numeric object ID", path.display())]
    MissingObjectId { path: PathBuf },
    #[error("test object '{}' has ID {id}, outside the supported i32 range", path.display())]
    ObjectIdOutOfRange { path: PathBuf, id: i64 },
    #[error("indexed AL object '{}' has unsupported kind '{kind}'", path.display())]
    InvalidObjectKind { path: PathBuf, kind: String },
    #[error("test procedure {object}.{procedure} is absent from the complete call graph")]
    MissingTestGraphNode { object: String, procedure: String },
    #[error("reachable call-graph node {node} has no graph metadata")]
    MissingGraphMetadata { node: usize },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestProcedure {
    pub name: String,
    pub line: u32,
    /// Handler procedure names declared by `[HandlerFunctions(...)]`.
    pub handler_functions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestCodeunit {
    pub name: String,
    pub id: i32,
    pub file: String,
    pub tests: Vec<TestProcedure>,
    /// Procedures marked `[TestInitialize]`, executed before each test method.
    pub test_initializers: Vec<TestProcedure>,
    /// Procedures marked `[TestCleanup]`, executed after each test method even
    /// when initialization or the test body fails.
    pub test_cleanups: Vec<TestProcedure>,
}

/// Discover all `[Test]` codeunits and procedures in workspace .al files.
pub fn discover_tests(workspace: &Workspace) -> Result<Vec<TestCodeunit>, TestQueryError> {
    let mut results = Vec::new();

    let sources =
        crate::workspace_sources::snapshot(workspace).map_err(super::WorkspaceQueryError::from)?;
    for source_file in &sources {
        let path = source_file.path.to_string_lossy().to_string();
        let source = source_file.text.as_bytes();

        // Every object in the file: a test codeunit after a table in the
        // same file was never discovered.
        for (object, root) in source_file.object_nodes() {
            if !al_syntax::language_data::is_test_container_kind(&object.info.kind) {
                continue;
            }
            let is_test_subtype = has_test_subtype(root, source);
            let test_procs = collect_test_procedures(root, source);
            let test_initializers =
                collect_procedures_with_attribute(root, source, "TestInitialize");
            let test_cleanups = collect_procedures_with_attribute(root, source, "TestCleanup");

            if is_test_subtype || !test_procs.is_empty() {
                results.push(TestCodeunit {
                    name: object.info.name.clone(),
                    id: object.normalized_id,
                    file: path.clone(),
                    tests: test_procs,
                    test_initializers,
                    test_cleanups,
                });
            }
        }
    }

    results.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(results)
}

/// A codeunit that [`discover_tests`] does not return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtherCodeunit {
    /// Declared in the workspace or a package, and not a test codeunit.
    /// `place` is the workspace file or the package.
    NotTest { name: String, place: String },
    /// A test codeunit of a package, which has no source to run locally.
    PackagedTests {
        name: String,
        package: String,
        /// The `[Test]` procedures the package's symbols list.
        methods: Vec<String>,
    },
}

/// What codeunit `id` is when [`discover_tests`] does not return it. `None`
/// when neither the workspace nor a loaded package declares it.
///
/// A package's symbols carry the `Subtype` property and the `[Test]`
/// attributes, which BC's compiler writes for every test codeunit. The
/// workspace wins over a package that has the same ID, because a package can
/// be an earlier build of the open project.
pub fn other_codeunit(
    workspace: &Workspace,
    id: i32,
) -> Result<Option<OtherCodeunit>, TestQueryError> {
    let sources =
        crate::workspace_sources::snapshot(workspace).map_err(super::WorkspaceQueryError::from)?;
    for source_file in &sources {
        for (object, _) in source_file.object_nodes() {
            if object.normalized_id == id
                && al_syntax::language_data::is_test_container_kind(&object.info.kind)
            {
                return Ok(Some(OtherCodeunit::NotTest {
                    name: object.info.name.clone(),
                    place: source_file.path.display().to_string(),
                }));
            }
        }
    }

    let mut not_test = None;
    for entry in workspace.symbols.get_by_id(ObjectKind::Codeunit, id) {
        if al_symbols::source_availability::is_workspace_package(&entry.package) {
            continue;
        }
        let methods: Vec<String> = entry
            .methods
            .iter()
            .filter(|method| {
                method
                    .attributes
                    .iter()
                    .any(|attribute| attribute.name.eq_ignore_ascii_case("Test"))
            })
            .map(|method| method.name.clone())
            .collect();
        let test_subtype = entry.properties.iter().any(|property| {
            property.name.eq_ignore_ascii_case("Subtype")
                && property.value.eq_ignore_ascii_case("Test")
        });
        if test_subtype || !methods.is_empty() {
            return Ok(Some(OtherCodeunit::PackagedTests {
                name: entry.name.clone(),
                package: entry.package.clone(),
                methods,
            }));
        }
        not_test.get_or_insert_with(|| OtherCodeunit::NotTest {
            name: entry.name.clone(),
            place: format!("package '{}'", entry.package),
        });
    }
    Ok(not_test)
}

/// One discovered test affected by a set of changed files.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedTest {
    pub codeunit_id: i32,
    pub codeunit_name: String,
    pub method_name: String,
    pub file: String,
    /// 1-based line number of the procedure declaration.
    pub line: u32,
}

/// How a set of [`AffectedTest`]s was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AffectedMode {
    /// Tests selected by transitive call-graph reachability: a test is affected
    /// iff it (or something it transitively calls) reaches a procedure/event of
    /// a changed object.
    CallGraph,
    /// Coarse fallback used when no changed path resolves to a graph node
    /// (e.g. the file isn't an indexed AL object): a test is affected iff its
    /// own source file is in the changed list.
    FileBased,
}

/// Result of [`affected_tests_detailed`]: the affected tests plus the mode that
/// produced them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedTestsResult {
    pub tests: Vec<AffectedTest>,
    pub mode: AffectedMode,
}

/// Return the tests affected by a set of changed files.
///
/// Prefers call-graph reachability: each changed file is mapped to
/// its AL object, every member (procedure / event / subscriber) of that object
/// seeds a backward walk of the call graph, and a test is affected iff its
/// procedure node is reached. This catches tests whose *helpers* changed — not
/// just tests whose own file changed — and ignores tests that only touch
/// unrelated code.
///
/// Falls back to the legacy file-name match when no changed path resolves to a
/// graph node (so the result is never worse than before). Use
/// [`affected_tests_detailed`] when you need to know which mode ran.
pub fn affected_tests(
    workspace: &Workspace,
    changed_paths: &[String],
) -> Result<Vec<AffectedTest>, TestQueryError> {
    Ok(affected_tests_detailed(workspace, changed_paths)?.tests)
}

/// Like [`affected_tests`] but also reports the [`AffectedMode`] used.
pub fn affected_tests_detailed(
    workspace: &Workspace,
    changed_paths: &[String],
) -> Result<AffectedTestsResult, TestQueryError> {
    if changed_paths.is_empty() {
        return Ok(AffectedTestsResult {
            tests: Vec::new(),
            mode: AffectedMode::CallGraph,
        });
    }

    if let Some(tests) = affected_via_call_graph(workspace, changed_paths)? {
        return Ok(AffectedTestsResult {
            tests,
            mode: AffectedMode::CallGraph,
        });
    }

    Ok(AffectedTestsResult {
        tests: affected_tests_file_based(workspace, changed_paths)?,
        mode: AffectedMode::FileBased,
    })
}

/// Files containing executable procedures transitively reachable from any
/// discovered `[Test]` method.
///
/// This is the production-code mutation boundary: it follows the same fully
/// resolved direct, interface, `Codeunit.Run`, event/subscriber, and trigger
/// edges as affected-test analysis, but in the forward direction. Test files
/// themselves are always included even if a malformed or incomplete graph
/// cannot resolve their procedure node.
pub fn files_reachable_from_tests(
    workspace: &Workspace,
) -> Result<HashSet<PathBuf>, TestQueryError> {
    let discovered = discover_tests(workspace)?;
    let mut files: HashSet<PathBuf> = discovered
        .iter()
        .map(|codeunit| PathBuf::from(&codeunit.file))
        .collect();
    if discovered.is_empty() {
        return Ok(files);
    }

    let insight = {
        let (insight, _cg_guard) = workspace.get_or_build_call_graph()?;
        insight
    };
    let mut graph = CallGraph::build_from_insight(&insight);
    al_insight::calls::resolve_all_workspace_call_edges(
        &workspace.file_index,
        &workspace.symbols,
        &insight,
        &mut graph,
    )?;

    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    for codeunit in &discovered {
        // Tests live only in codeunits; the file's first object may be a
        // table the codeunit sits after.
        let kind = ObjectKind::Codeunit;
        let object = codeunit.name.to_lowercase();
        for procedure in &codeunit.tests {
            let key = NodeKey::Procedure(kind, object.clone(), procedure.name.to_lowercase());
            let node = CallGraph::node_id_for(&insight, &key).ok_or_else(|| {
                TestQueryError::MissingTestGraphNode {
                    object: codeunit.name.clone(),
                    procedure: procedure.name.clone(),
                }
            })?;
            if seen.insert(node) {
                queue.push_back(node);
            }
        }
    }

    while let Some(node) = queue.pop_front() {
        for edge in graph.callees_of(node) {
            if seen.insert(edge.to) {
                queue.push_back(edge.to);
            }
        }
    }

    for node in seen {
        let Some(graph_node) = insight
            .graph
            .node_weight(petgraph::graph::NodeIndex::new(node.0))
        else {
            return Err(TestQueryError::MissingGraphMetadata { node: node.0 });
        };
        let (kind, object_name) = match graph_node {
            al_insight::graph::InsightNode::Object { kind, name, .. } => (*kind, name),
            al_insight::graph::InsightNode::Procedure {
                object_kind,
                object_name,
                ..
            }
            | al_insight::graph::InsightNode::Event {
                object_kind,
                object_name,
                ..
            }
            | al_insight::graph::InsightNode::Subscriber {
                object_kind,
                object_name,
                ..
            } => (*object_kind, object_name),
        };
        if let Some(path) = workspace
            .file_index
            .object_path_of_kind(object_name, &[kind.al_keyword()])
        {
            files.insert(path);
        }
    }

    Ok(files)
}

/// Call-graph affected-test detection.
///
/// Returns `None` (signalling the caller to fall back to file matching) when no
/// changed path resolves to an indexed AL object, or when the changed objects
/// have no members in the graph — i.e. when a call-graph answer would be
/// vacuous rather than merely empty.
fn affected_via_call_graph(
    workspace: &Workspace,
    changed_paths: &[String],
) -> Result<Option<Vec<AffectedTest>>, TestQueryError> {
    // Map every changed file to the (kind, name) of each AL object it declares.
    let mut want = HashSet::new();
    for path in changed_paths {
        want.extend(object_identities_for_path(workspace, path)?);
    }
    if want.is_empty() {
        return Ok(None);
    }

    // The cached workspace call graph only resolves high-fanout "Tier 1" files
    // eagerly. For affected-test detection a missing edge is a false negative
    // (a dependent test silently skipped), so build a fully-resolved graph over
    // the node-complete cached insight graph. `get_or_build_call_graph` has
    // already registered every workspace node and enriched the symbol index.
    let insight = {
        let (insight, _cg_guard) = workspace.get_or_build_call_graph()?;
        insight
    };
    let mut cg = CallGraph::build_from_insight(&insight);
    al_insight::calls::resolve_all_workspace_call_edges(
        &workspace.file_index,
        &workspace.symbols,
        &insight,
        &mut cg,
    )?;

    // Seeds: every procedure / event / subscriber node of a changed object.
    let mut seeds: Vec<NodeId> = Vec::new();
    for (key, indices) in insight.index.iter() {
        let belongs = match key {
            NodeKey::Procedure(kind, obj, _)
            | NodeKey::Event(kind, obj, _)
            | NodeKey::Subscriber(kind, obj, _) => want.contains(&(*kind, obj.clone())),
            NodeKey::Object(..) => false,
        };
        if belongs {
            seeds.extend(indices.iter().map(|idx| NodeId::from(*idx)));
        }
    }
    // A table or table extension has few graph members of its own, but its
    // fields are read and written by every procedure holding its records.
    // One walk of the workspace for all the changed tables.
    let tables = changed_tables(workspace, &want);
    for (kind, object, procedure) in
        al_insight::analysis::workspace_procedures_using_tables(&workspace.file_index, &tables)
    {
        let (object, procedure) = (object.to_lowercase(), procedure.to_lowercase());
        // A subscriber or an event publisher has its own node kind.
        seeds.extend(
            [
                NodeKey::Procedure(kind, object.clone(), procedure.clone()),
                NodeKey::Subscriber(kind, object.clone(), procedure.clone()),
                NodeKey::Event(kind, object, procedure),
            ]
            .iter()
            .find_map(|key| CallGraph::node_id_for(&insight, key)),
        );
    }
    if seeds.is_empty() {
        // Changed object(s) exist but contribute no graph members (e.g. an
        // empty table). Don't claim a precise empty answer — let the caller
        // fall back to file matching.
        return Ok(None);
    }

    let reachable = cg.reachable_callers(seeds);

    let mut affected = Vec::new();
    for cu in discover_tests(workspace)? {
        let kind = ObjectKind::Codeunit;
        let obj_lower = cu.name.to_lowercase();
        for proc in &cu.tests {
            let key = NodeKey::Procedure(kind, obj_lower.clone(), proc.name.to_lowercase());
            let node_id = CallGraph::node_id_for(&insight, &key).ok_or_else(|| {
                TestQueryError::MissingTestGraphNode {
                    object: cu.name.clone(),
                    procedure: proc.name.clone(),
                }
            })?;
            if reachable.contains(&node_id) {
                affected.push(AffectedTest {
                    codeunit_id: cu.id,
                    codeunit_name: cu.name.clone(),
                    method_name: proc.name.clone(),
                    file: cu.file.clone(),
                    line: proc.line,
                });
            }
        }
    }
    Ok(Some(affected))
}

/// The tables whose records a change to `objects` affects: a changed table
/// itself, and the table a changed table extension extends.
fn changed_tables(workspace: &Workspace, objects: &HashSet<(ObjectKind, String)>) -> Vec<String> {
    let mut tables: Vec<String> = objects
        .iter()
        .filter_map(|(kind, name)| match kind {
            ObjectKind::Table => Some(name.clone()),
            ObjectKind::TableExtension => workspace
                .symbols
                .get_by_name(name)
                .iter()
                .find(|entry| entry.kind == ObjectKind::TableExtension)
                .and_then(|entry| entry.extends.clone()),
            _ => None,
        })
        .collect();
    tables.sort_by_key(|table| table.to_lowercase());
    tables.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    tables
}

/// Resolve the `(ObjectKind, lowercased name)` of every AL object declared in
/// `path`, using the file index's cached object info: a file declaring a table
/// and then a codeunit changes both. Tries the path as given, then its
/// canonical form (the daemon and the index may disagree on absolute vs
/// symlinked paths).
fn object_identities_for_path(
    workspace: &Workspace,
    path: &str,
) -> Result<Vec<(ObjectKind, String)>, TestQueryError> {
    let from_info = |path: &std::path::Path,
                     info: &al_source::file_index::CachedObjectInfo|
     -> Result<(ObjectKind, String), TestQueryError> {
        let kind =
            info.kind
                .parse::<ObjectKind>()
                .map_err(|_| TestQueryError::InvalidObjectKind {
                    path: path.to_path_buf(),
                    kind: info.kind.clone(),
                })?;
        Ok((kind, info.name.to_lowercase()))
    };

    let p = std::path::Path::new(path);
    let mut infos = workspace.file_index.object_infos_in(p);
    let mut indexed_path = p.to_path_buf();
    if infos.is_empty() {
        if let Ok(canon) = p.canonicalize() {
            infos = workspace.file_index.object_infos_in(&canon);
            indexed_path = canon;
        }
    }
    infos
        .iter()
        .map(|info| from_info(&indexed_path, info))
        .collect()
}

/// Legacy fallback: a test is affected iff its own file is in `changed_paths`.
fn affected_tests_file_based(
    workspace: &Workspace,
    changed_paths: &[String],
) -> Result<Vec<AffectedTest>, TestQueryError> {
    // Normalise both sides to absolute path strings for comparison.
    let normalised_changed: HashSet<String> = changed_paths
        .iter()
        .map(|p| {
            std::path::Path::new(p)
                .canonicalize()
                .ok()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.clone())
        })
        .collect();

    let mut affected = Vec::new();
    for cu in discover_tests(workspace)? {
        let cu_canonical = std::path::Path::new(&cu.file)
            .canonicalize()
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|| cu.file.clone());
        if normalised_changed.contains(&cu_canonical) || normalised_changed.contains(&cu.file) {
            for proc in cu.tests {
                affected.push(AffectedTest {
                    codeunit_id: cu.id,
                    codeunit_name: cu.name.clone(),
                    method_name: proc.name,
                    file: cu.file.clone(),
                    line: proc.line,
                });
            }
        }
    }
    Ok(affected)
}

/// Return whether the codeunit has a `Subtype = Test` property.
pub fn has_test_subtype(root: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit {
            let node = cursor.node();
            if node.kind() == "property_assignment" {
                if let Ok(text) = node.utf8_text(source) {
                    if let Some((key, value)) = text.split_once('=') {
                        let k = key.trim();
                        let v = value.trim().trim_end_matches(';').trim().trim_matches('\'');
                        if k.eq_ignore_ascii_case("subtype") && v.eq_ignore_ascii_case("test") {
                            return true;
                        }
                    }
                }
            }
        }
        if (!did_visit && cursor.goto_first_child()) || cursor.goto_next_sibling() {
            did_visit = false;
        } else if cursor.goto_parent() {
            did_visit = true;
            if cursor.node() == root {
                break;
            }
        } else {
            break;
        }
    }
    false
}

pub fn collect_test_procedures(root: tree_sitter::Node, source: &[u8]) -> Vec<TestProcedure> {
    let mut procs = Vec::new();
    collect_test_procs_iterative(root, source, &mut procs);
    procs
}

/// Collect procedures carrying an exact AL attribute name. Attribute arguments
/// are ignored here; lifecycle attributes do not accept any.
pub fn collect_procedures_with_attribute(
    root: tree_sitter::Node,
    source: &[u8],
    attribute: &str,
) -> Vec<TestProcedure> {
    let mut procedures = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "procedure_declaration" {
            if has_exact_attribute(node, source, attribute) {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(source).ok())
                {
                    procedures.push(TestProcedure {
                        name: al_syntax::clean_identifier(name),
                        line: procedure_line(node),
                        handler_functions: Vec::new(),
                    });
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    procedures.sort_by_key(|procedure| procedure.line);
    procedures
}

/// The 1-based line of a declaration's `procedure` keyword.
///
/// Not the node's own start: the grammar nests a procedure's attributes inside
/// the declaration, and a `[Test]` procedure always has one.
fn procedure_line(node: tree_sitter::Node<'_>) -> u32 {
    al_syntax::procedure_keyword_row(node).unwrap_or_else(|| node.start_position().row) as u32 + 1
}

fn has_exact_attribute(proc_node: tree_sitter::Node, source: &[u8], wanted: &str) -> bool {
    let matches = |node: tree_sitter::Node| {
        node.utf8_text(source).ok().is_some_and(|text| {
            let inner = text.trim().trim_start_matches('[').trim_end_matches(']');
            let name = inner.split(['(', ';']).next().unwrap_or("").trim();
            name.eq_ignore_ascii_case(wanted)
        })
    };
    let mut cursor = proc_node.walk();
    if proc_node
        .children(&mut cursor)
        .any(|child| child.kind() == "attribute" && matches(child))
    {
        return true;
    }
    let mut sibling = proc_node.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute" if matches(node) => return true,
            "attribute" | "comment" => {}
            _ => break,
        }
        sibling = node.prev_sibling();
    }
    false
}

/// Iterative tree-walk (despite the historical `_recursive` name, retained
/// elsewhere in this crate's history): uses `tree_sitter::TreeCursor`
/// goto_first_child / goto_next_sibling / goto_parent. No self-recursion,
/// no Vec stack needed because the cursor is the stack.
fn collect_test_procs_iterative(
    root: tree_sitter::Node,
    source: &[u8],
    procs: &mut Vec<TestProcedure>,
) {
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit {
            let node = cursor.node();
            if node.kind() == "procedure_declaration" {
                if has_test_attribute(node, source) {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        if let Ok(name) = name_node.utf8_text(source) {
                            procs.push(TestProcedure {
                                name: al_syntax::clean_identifier(name),
                                line: procedure_line(node),
                                handler_functions: handler_functions(node, source),
                            });
                        }
                    }
                }
                // Skip children of procedure_declaration
                did_visit = true;
                continue;
            }
        }
        if !did_visit && cursor.goto_first_child() {
            did_visit = false;
            continue;
        }
        if cursor.goto_next_sibling() {
            did_visit = false;
            continue;
        }
        if cursor.goto_parent() {
            did_visit = true;
            continue;
        }
        break;
    }
}

fn handler_functions(proc_node: tree_sitter::Node, source: &[u8]) -> Vec<String> {
    for attribute in procedure_attributes(proc_node) {
        let text = attribute.utf8_text(source).unwrap_or("").trim();
        let Some(open) = text.find('(') else { continue };
        let name = text[..open].trim().trim_start_matches('[').trim();
        if !name.eq_ignore_ascii_case("HandlerFunctions") {
            continue;
        }
        let inner = text[open + 1..]
            .trim_end_matches(']')
            .trim_end_matches(')')
            .trim()
            .trim_matches('\'');
        return inner
            .split(',')
            .map(|handler| {
                handler
                    .trim()
                    .trim_matches('\'')
                    .trim_matches('"')
                    .to_string()
            })
            .filter(|handler| !handler.is_empty())
            .collect();
    }
    Vec::new()
}

/// The attributes of a procedure: those inside its declaration and those right
/// before it, with comments between them skipped.
pub(in crate::queries) fn procedure_attributes(
    proc_node: tree_sitter::Node<'_>,
) -> Vec<tree_sitter::Node<'_>> {
    let mut attributes = Vec::new();
    let mut cursor = proc_node.walk();
    attributes.extend(
        proc_node
            .children(&mut cursor)
            .filter(|node| node.kind() == "attribute"),
    );
    let mut sibling = proc_node.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute" => attributes.push(node),
            "comment" => {}
            _ => break,
        }
        sibling = node.prev_sibling();
    }
    attributes
}

fn has_test_attribute(proc_node: tree_sitter::Node, source: &[u8]) -> bool {
    procedure_attributes(proc_node)
        .iter()
        .filter_map(|attribute| attribute.utf8_text(source).ok())
        .any(is_test_attribute)
}

/// Return true if the attribute text is `[Test]` (case-insensitive, not TestPermissions etc.).
pub fn is_test_attribute(text: &str) -> bool {
    attribute_names(text).any(|name| name.eq_ignore_ascii_case("test"))
}

/// The AL attributes that make the test framework invoke a procedure without
/// anything calling it.
///
/// The thirteen UI handlers Microsoft documents under "Create handler methods",
/// plus the per-test lifecycle pair. A handler must be reachable by the
/// framework, so it is never `local` and nothing calls it by name.
const FRAMEWORK_INVOKED_ATTRIBUTES: &[&str] = &[
    "test",
    "testinitialize",
    "testcleanup",
    "messagehandler",
    "confirmhandler",
    "strmenuhandler",
    "pagehandler",
    "modalpagehandler",
    "reporthandler",
    "requestpagehandler",
    "sendnotificationhandler",
    "hyperlinkhandler",
    "recallnotificationhandler",
    "sessionsettingshandler",
    "filterpagehandler",
    "httpclienthandler",
];

/// True for an attribute that makes the test framework invoke the procedure.
///
/// Reporting these as untested production code was a false positive on every
/// test suite of any size: a `[MessageHandler]` is not `local`, nothing calls
/// it, and it cannot be covered by construction.
///
/// <https://learn.microsoft.com/dynamics365/business-central/dev-itpro/developer/devenv-creating-handler-methods>
pub fn is_framework_invoked_attribute(text: &str) -> bool {
    attribute_names(text).any(|name| {
        FRAMEWORK_INVOKED_ATTRIBUTES
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
    })
}

/// The attribute names in one `[A; B(x)]` block, without arguments.
fn attribute_names(text: &str) -> impl Iterator<Item = &str> {
    text.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(';')
        .map(|part| {
            let part = part.trim();
            part.split_once('(').map_or(part, |(name, _)| name).trim()
        })
}

#[cfg(test)]
mod test_discovery {
    use super::*;
    use al_syntax::AlParser;

    /// A `[Test]` procedure always carries an attribute, and the grammar nests
    /// it inside the declaration, so the node's own row is the attribute's
    /// line. Every reported test line was one line high.
    #[test]
    fn a_test_procedure_reports_its_procedure_keyword_line() {
        let source = "codeunit 50100 \"My Tests\"\n\
                      {\n\
                      \x20   Subtype = Test;\n\
                      \n\
                      \x20   [Test]\n\
                      \x20   procedure TestSomething()\n\
                      \x20   begin\n\
                      \x20   end;\n\
                      }\n";
        let parsed = AlParser::parse_quick(source);
        let procs = collect_test_procedures(parsed.tree.root_node(), source.as_bytes());
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].name, "TestSomething");
        assert_eq!(
            procs[0].line, 6,
            "line 5 is the [Test] attribute, line 6 is the procedure"
        );
    }

    #[test]
    fn test_attribute_detection() {
        assert!(is_test_attribute("[test]"));
        assert!(is_test_attribute("[Test]"));
        assert!(!is_test_attribute("[TestPermissions(All)]"));
        assert!(!is_test_attribute("[TestInitialize]"));
        assert!(!is_test_attribute("[TestCleanup]"));
    }

    #[test]
    fn discover_test_procedures_from_source() {
        let source = r#"codeunit 50100 "My Tests"
{
    Subtype = Test;

    [Test]
    procedure TestSomething()
    begin
    end;

    [Test]
    procedure TestAnotherThing()
    begin
    end;

    procedure NotATest()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let tree = &result.tree;
        let root = tree.root_node();
        let bytes = source.as_bytes();

        let procs = collect_test_procedures(root, bytes);
        assert_eq!(
            procs.len(),
            2,
            "Expected 2 test procs, got: {:?}",
            procs.iter().map(|p| &p.name).collect::<Vec<_>>()
        );
        assert_eq!(procs[0].name, "TestSomething");
        assert_eq!(procs[1].name, "TestAnotherThing");
    }

    #[test]
    fn discovers_lifecycle_procedures_separately() {
        let source = r#"codeunit 50100 "My Tests"
{
    Subtype = Test;
    [TestInitialize]
    procedure SetUp() begin end;
    [Test]
    procedure Runs() begin end;
    [TestCleanup]
    procedure TearDown() begin end;
}"#;
        let parsed = AlParser::parse_quick(source);
        let root = parsed.tree.root_node();
        let init = collect_procedures_with_attribute(root, source.as_bytes(), "TestInitialize");
        let cleanup = collect_procedures_with_attribute(root, source.as_bytes(), "TestCleanup");
        assert_eq!(
            init.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["SetUp"]
        );
        assert_eq!(
            cleanup.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["TearDown"]
        );
        assert_eq!(collect_test_procedures(root, source.as_bytes()).len(), 1);
    }

    #[test]
    fn discover_test_subtype() {
        let source = r#"codeunit 50100 "My Tests"
{
    Subtype = Test;

    procedure Setup()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let tree = &result.tree;
        let root = tree.root_node();
        let bytes = source.as_bytes();
        assert!(has_test_subtype(root, bytes));
    }

    #[test]
    fn non_test_codeunit_ignored() {
        let source = r#"codeunit 50101 "Regular Codeunit"
{
    procedure DoSomething()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let tree = &result.tree;
        let root = tree.root_node();
        let bytes = source.as_bytes();
        assert!(!has_test_subtype(root, bytes));
        let procs = collect_test_procedures(root, bytes);
        assert!(procs.is_empty());
    }

    #[test]
    fn discover_tests_empty_workspace() {
        let workspace = al_workspace::Workspace::new();
        let results = discover_tests(&workspace).unwrap();
        assert!(results.is_empty());
    }
}

#[cfg(test)]
mod subtype_tests {
    use super::*;
    use al_syntax::AlParser;

    #[test]
    fn subtype_normal_is_not_a_test_codeunit() {
        let source = r#"codeunit 50200 "Normal Codeunit"
{
    Subtype = Normal;

    procedure TestSomething()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let root = result.tree.root_node();
        let bytes = source.as_bytes();
        assert!(
            !has_test_subtype(root, bytes),
            "Subtype = Normal must not be detected as a test subtype"
        );
    }

    #[test]
    fn subtype_test_is_detected() {
        let source = r#"codeunit 50201 "Test Codeunit"
{
    Subtype = Test;

    procedure Setup()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let root = result.tree.root_node();
        let bytes = source.as_bytes();
        assert!(
            has_test_subtype(root, bytes),
            "Subtype = Test must be detected as a test subtype"
        );
    }

    #[test]
    fn test_word_in_comment_does_not_change_subtype() {
        let source = r#"codeunit 50202 "Normal Codeunit With Comment"
{
    // This codeunit has test-like naming but is NOT a test codeunit
    Subtype = Normal;

    procedure Run()
    begin
    end;
}
"#;
        let result = AlParser::parse_quick(source);
        let root = result.tree.root_node();
        let bytes = source.as_bytes();
        assert!(
            !has_test_subtype(root, bytes),
            "comment containing 'test' must not change the subtype"
        );
    }
}

#[cfg(test)]
mod affected_call_graph {
    use super::*;
    use std::path::PathBuf;

    const HELPER: &str = r#"codeunit 50100 Helper
{
    procedure DoWork()
    begin
    end;
}
"#;

    const UNRELATED: &str = r#"codeunit 50101 Unrelated
{
    procedure Other()
    begin
    end;
}
"#;

    const MIDCU: &str = r#"codeunit 50102 MidCu
{
    procedure Middle()
    var
        H: Codeunit Helper;
    begin
        H.DoWork();
    end;
}
"#;

    const TESTS: &str = r#"codeunit 50103 MyTests
{
    Subtype = Test;

    [Test]
    procedure TestDirect()
    var
        H: Codeunit Helper;
    begin
        H.DoWork();
    end;

    [Test]
    procedure TestTransitive()
    var
        M: Codeunit MidCu;
    begin
        M.Middle();
    end;

    [Test]
    procedure TestUnrelated()
    var
        U: Codeunit Unrelated;
    begin
        U.Other();
    end;
}
"#;

    fn build_ws() -> Workspace {
        let ws = Workspace::new();
        ws.file_index
            .add_file(PathBuf::from("/ws/helper.al"), HELPER.to_string());
        ws.file_index
            .add_file(PathBuf::from("/ws/unrelated.al"), UNRELATED.to_string());
        ws.file_index
            .add_file(PathBuf::from("/ws/midcu.al"), MIDCU.to_string());
        ws.file_index
            .add_file(PathBuf::from("/ws/tests.al"), TESTS.to_string());
        ws.file_index.add_file(
            PathBuf::from("/ws/unused.al"),
            "codeunit 50104 Unused { procedure NeverCalled() begin end; }".to_string(),
        );
        ws
    }

    fn affected_names(ws: &Workspace, changed: &[&str]) -> (AffectedMode, Vec<String>) {
        let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
        let result = affected_tests_detailed(ws, &changed).unwrap();
        let mut names: Vec<String> = result.tests.iter().map(|t| t.method_name.clone()).collect();
        names.sort();
        (result.mode, names)
    }

    #[test]
    fn changing_helper_marks_direct_and_transitive_callers() {
        let ws = build_ws();
        let (mode, names) = affected_names(&ws, &["/ws/helper.al"]);
        assert_eq!(mode, AffectedMode::CallGraph, "should use the call graph");
        assert!(
            names.contains(&"TestDirect".to_string()),
            "direct caller affected; got {names:?}"
        );
        assert!(
            names.contains(&"TestTransitive".to_string()),
            "transitive caller A->B->H affected; got {names:?}"
        );
        assert!(
            !names.contains(&"TestUnrelated".to_string()),
            "unrelated test must not be affected; got {names:?}"
        );
        assert_eq!(names.len(), 2, "exactly the two reachable tests: {names:?}");
    }

    #[test]
    fn changing_unrelated_proc_does_not_mark_helper_callers() {
        let ws = build_ws();
        let (mode, names) = affected_names(&ws, &["/ws/unrelated.al"]);
        assert_eq!(mode, AffectedMode::CallGraph);
        assert_eq!(
            names,
            vec!["TestUnrelated".to_string()],
            "only the test that calls Unrelated is affected; got {names:?}"
        );
    }

    #[test]
    fn changing_intermediate_marks_only_transitive_caller() {
        let ws = build_ws();
        let (mode, names) = affected_names(&ws, &["/ws/midcu.al"]);
        assert_eq!(mode, AffectedMode::CallGraph);
        assert_eq!(
            names,
            vec!["TestTransitive".to_string()],
            "only TestTransitive reaches MidCu; got {names:?}"
        );
    }

    #[test]
    fn changing_the_test_file_itself_marks_all_its_tests() {
        let ws = build_ws();
        let (mode, names) = affected_names(&ws, &["/ws/tests.al"]);
        assert_eq!(mode, AffectedMode::CallGraph);
        assert_eq!(
            names,
            vec![
                "TestDirect".to_string(),
                "TestTransitive".to_string(),
                "TestUnrelated".to_string()
            ]
        );
    }

    /// Helper is the second object of the changed file. Only the file's first
    /// object was seeded, so the tests calling Helper were not affected.
    #[test]
    fn changing_a_file_marks_callers_of_its_second_object() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/ws/helper.al"),
            format!(
                "codeunit 50105 Leading\n{{\n    procedure Nothing()\n    begin\n    end;\n}}\n\n{HELPER}"
            ),
        );
        ws.file_index
            .add_file(PathBuf::from("/ws/unrelated.al"), UNRELATED.to_string());
        ws.file_index
            .add_file(PathBuf::from("/ws/midcu.al"), MIDCU.to_string());
        ws.file_index
            .add_file(PathBuf::from("/ws/tests.al"), TESTS.to_string());

        let (mode, names) = affected_names(&ws, &["/ws/helper.al"]);
        assert_eq!(mode, AffectedMode::CallGraph);
        assert_eq!(
            names,
            vec!["TestDirect".to_string(), "TestTransitive".to_string()],
            "Helper's direct and transitive callers; got {names:?}"
        );
    }

    #[test]
    fn unindexed_changed_path_falls_back_to_file_based() {
        let ws = build_ws();
        let (mode, names) = affected_names(&ws, &["/ws/does-not-exist.al"]);
        assert_eq!(
            mode,
            AffectedMode::FileBased,
            "must report the fallback mode"
        );
        assert!(names.is_empty(), "no test file changed; got {names:?}");
    }

    #[test]
    fn empty_changed_set_is_empty() {
        let ws = build_ws();
        let result = affected_tests_detailed(&ws, &[]).unwrap();
        assert!(result.tests.is_empty());
    }

    /// A table extension has no procedures, so call edges alone found no
    /// test; its fields are used by every procedure holding a Customer.
    #[test]
    fn changing_a_table_extension_marks_tests_holding_its_records() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/ws/custext.al"),
            r#"tableextension 50100 "Cust Ext" extends Customer
{
    fields
    {
        field(50100; "Loyalty Tier"; Code[10]) { }
    }
}
"#
            .to_string(),
        );
        ws.file_index.add_file(
            PathBuf::from("/ws/mgt.al"),
            r#"codeunit 50101 "Loyalty Mgt"
{
    procedure SetTier(var Cust: Record Customer; Tier: Code[10])
    begin
        Cust."Loyalty Tier" := Tier;
    end;
}
"#
            .to_string(),
        );
        ws.file_index.add_file(
            PathBuf::from("/ws/tests.al"),
            r#"codeunit 50110 "Loyalty Test"
{
    Subtype = Test;

    [Test]
    procedure ThroughMgt()
    var
        Mgt: Codeunit "Loyalty Mgt";
        C: Record Integer;
    begin
        Mgt.SetTier(C, 'GOLD');
    end;

    [Test]
    procedure Direct()
    var
        Cust: Record Customer;
    begin
        Cust."Loyalty Tier" := '';
    end;

    [Test]
    procedure Unrelated()
    var
        V: Record Vendor;
    begin
        V.Init();
    end;

    [Test]
    procedure ThroughTempBuffer()
    var
        Buffer: Record Customer temporary;
    begin
        Buffer.Insert();
    end;

    [Test]
    procedure ThroughOnRun()
    begin
        Codeunit.Run(Codeunit::"Loyalty Job");
    end;
}
"#
            .to_string(),
        );
        ws.file_index.add_file(
            PathBuf::from("/ws/job.al"),
            r#"codeunit 50102 "Loyalty Job"
{
    trigger OnRun()
    var
        Cust: Record Customer;
    begin
        Cust.Modify();
    end;
}
"#
            .to_string(),
        );
        let (mode, names) = affected_names(&ws, &["/ws/custext.al"]);
        assert_eq!(mode, AffectedMode::CallGraph);
        assert_eq!(
            names,
            vec![
                "Direct".to_string(),
                "ThroughMgt".to_string(),
                "ThroughOnRun".to_string(),
                "ThroughTempBuffer".to_string()
            ]
        );
    }

    #[test]
    fn forward_test_reachability_includes_production_files_not_only_test_files() {
        let ws = build_ws();
        let files = files_reachable_from_tests(&ws).unwrap();
        for expected in [
            "/ws/tests.al",
            "/ws/helper.al",
            "/ws/midcu.al",
            "/ws/unrelated.al",
        ] {
            assert!(
                files.contains(&PathBuf::from(expected)),
                "reachable set must include {expected}: {files:?}"
            );
        }
        assert!(
            !files.contains(&PathBuf::from("/ws/unused.al")),
            "uncalled production code must stay outside affected-only mutation scope"
        );
    }
}
