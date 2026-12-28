//! Test-to-code coverage mapping — `al test-coverage`.
//!
//! Static reachability only, with no evidence of execution at runtime.
//! Maps test procedures to reachable production
//! procedures. A conservative direct pass handles uniquely named bare calls;
//! the resolved workspace call graph supplies qualified member, transitive,
//! event, trigger, `Codeunit.Run`, and interface-dispatch edges.
//!
//! The graph pass also credits polymorphic/indirect dispatch:
//! - **interface dispatch** — `IFoo`-typed `.Bar()` covers `Bar` in every
//!   implementor;
//! - **`Codeunit.Run(Codeunit::"X")`** covers `X.OnRun`;
//! - **event publish sites** cover the bound `[EventSubscriber]` handlers.
//!
//! Overloaded/otherwise ambiguous calls are never silently credited. They are
//! returned in `unresolvedCalls`. The graph combines overload bodies, so
//! traversal stops at ambiguous targets even when argument types could
//! distinguish them. An overloaded test root is resolved from its own body.
//!
//! Output: per-test-procedure list of called production procedures, plus a
//! reverse map of untested public production procedures.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet, VecDeque};

use serde::Serialize;

use crate::queries::tests::{
    has_test_subtype, is_framework_invoked_attribute, is_test_attribute, procedure_attributes,
};
use al_insight::calls::{resolve_procedure_calls, ObjectScope, ProcedureCalls};
use al_insight::graph::{InsightNode, NodeKey};
use al_insight::index::{CallGraph, EdgeKind, NodeId};
use al_symbols::ObjectKind;
use al_workspace::Workspace;

#[derive(Debug, thiserror::Error)]
pub enum TestCoverageError {
    #[error(transparent)]
    Workspace(#[from] super::WorkspaceQueryError),
    #[error(transparent)]
    Graph(#[from] al_workspace::CallGraphBuildError),
}

/// A production procedure identified as being covered by tests.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoveredProcedure {
    pub name: String,
    pub object: String,
    pub file: String,
    /// Line number of the procedure declaration (1-based).
    pub line: u32,
}

/// A public production procedure with no test coverage.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UntestedProcedure {
    pub name: String,
    pub object: String,
    pub file: String,
    /// Line number (1-based).
    pub line: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestCoverageEntry {
    pub codeunit: String,
    pub test_procedure: String,
    /// Production procedures reachable from this test.
    pub covers: Vec<CoveredProcedure>,
    /// Calls that could not be resolved to one qualified production procedure.
    pub unresolved_calls: Vec<UnresolvedCoverageCall>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnresolvedCoverageCall {
    pub name: String,
    pub candidates: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageReport {
    pub coverage: Vec<TestCoverageEntry>,
    /// Public production procedures not called by any test.
    pub untested: Vec<UntestedProcedure>,
}

#[derive(Debug, Clone)]
struct ProcDef {
    kind: ObjectKind,
    name: String,
    object: String,
    file: String,
    line: u32,
    is_local: bool,
    /// True for a declaration the test framework invokes by attribute — a
    /// `[Test]` method, a UI handler, or a `[TestInitialize]`/`[TestCleanup]`.
    /// Such a procedure is test code, so it is neither creditable as covered
    /// production code nor reportable as untested.
    is_test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProcKey {
    kind: ObjectKind,
    object: String,
    name: String,
}

impl ProcKey {
    fn new(kind: ObjectKind, object: &str, name: &str) -> Self {
        Self {
            kind,
            object: object.identifier_key(),
            name: name.identifier_key(),
        }
    }
}

// Keep typed identities until both passes finish, without changing the report schema.
struct PendingEntry {
    root_calls: Option<Box<ProcedureCalls>>,
    entry: TestCoverageEntry,
    seen_covered: HashSet<ProcKey>,
}

pub fn test_coverage(workspace: &Workspace) -> Result<CoverageReport, TestCoverageError> {
    let sources =
        crate::workspace_sources::snapshot(workspace).map_err(super::WorkspaceQueryError::from)?;
    let all_procs = collect_all_procedures(&sources);

    let mut proc_by_name: HashMap<String, Vec<&ProcDef>> = HashMap::new();
    let mut proc_by_key: HashMap<ProcKey, Vec<&ProcDef>> = HashMap::new();
    for p in &all_procs {
        proc_by_name
            .entry(p.name.identifier_key())
            .or_default()
            .push(p);
        proc_by_key
            .entry(ProcKey::new(p.kind, &p.object, &p.name))
            .or_default()
            .push(p);
    }

    let mut coverage: Vec<PendingEntry> = Vec::new();
    let mut covered_proc_keys: HashSet<ProcKey> = HashSet::new();

    for source_file in &sources {
        let source = source_file.text.as_bytes();
        for object in &source_file.objects {
            if !al_syntax::language_data::is_test_container_kind(&object.info.kind) {
                continue;
            }
            let range = object.info.range;
            let Some(object_node) = source_file
                .tree
                .root_node()
                .descendant_for_byte_range(range.start_byte, range.end_byte)
            else {
                continue;
            };
            if !has_test_subtype(object_node, source) {
                continue;
            }

            collect_coverage_from_tree(
                object_node,
                &source_file.text,
                &object.info.name,
                &proc_by_name,
                &proc_by_key,
                &mut coverage,
                &mut covered_proc_keys,
            );
        }
    }

    // Supplement uniquely resolved bare calls with the qualified, transitive
    // workspace call graph. Runs before `untested` is computed so a reachable
    // procedure is not reported as a false-negative.
    augment_coverage_with_call_graph(
        workspace,
        &proc_by_key,
        &mut coverage,
        &mut covered_proc_keys,
    )?;

    let untested: Vec<UntestedProcedure> = all_procs
        .iter()
        .filter(|p| {
            !p.is_local
                && !p.is_test
                && !covered_proc_keys.contains(&ProcKey::new(p.kind, &p.object, &p.name))
        })
        .map(|p| UntestedProcedure {
            name: p.name.clone(),
            object: p.object.clone(),
            file: p.file.clone(),
            line: p.line,
        })
        .collect();

    Ok(CoverageReport {
        coverage: coverage.into_iter().map(|pending| pending.entry).collect(),
        untested,
    })
}

/// Credit qualified transitive reachability on top of the conservative bare
/// call pass.
///
/// The shared call graph resolves receiver types, same-object calls, event and
/// trigger flow, `Codeunit.Run`, and interface dispatch. We walk all executable
/// forward edge kinds, but never turn a graph node representing multiple AL
/// overload declarations into a coverage claim: that ambiguity is returned to
/// the caller instead.
fn augment_coverage_with_call_graph(
    workspace: &Workspace,
    proc_by_key: &HashMap<ProcKey, Vec<&ProcDef>>,
    coverage: &mut [PendingEntry],
    covered_keys: &mut HashSet<ProcKey>,
) -> Result<(), al_workspace::CallGraphBuildError> {
    if coverage.is_empty() {
        return Ok(());
    }

    // Build a fully-resolved call graph (same as the affected-test path). This
    // resolves every workspace procedure's edges, including the indirect
    // ones, so a low-fanout test file is not silently skipped.
    let (insight, _cg_guard) = workspace.get_or_build_call_graph()?;
    let mut cg = CallGraph::build_from_insight(&insight);
    al_insight::calls::resolve_all_workspace_call_edges(
        &workspace.file_index,
        &workspace.symbols,
        &insight,
        &mut cg,
    )?;

    for PendingEntry {
        root_calls,
        entry,
        seen_covered,
    } in coverage.iter_mut()
    {
        let Some(test_node) = find_procedure_node(&insight, &entry.codeunit, &entry.test_procedure)
        else {
            continue;
        };

        let mut seen_nodes = HashSet::from([test_node]);
        let mut queue = VecDeque::new();
        // The workspace graph unions all bodies under one name. Only the
        // attributed declaration supplies the first hop for an overloaded test.
        let root_graph = root_calls.as_deref().map(|calls| {
            let mut graph = cg.with_shared_nodes(&insight);
            resolve_procedure_calls(
                calls,
                ObjectKind::Codeunit,
                &entry.codeunit,
                &entry.test_procedure,
                &workspace.symbols,
                &insight,
                &mut graph,
            );
            graph
        });
        for edge in root_graph.as_ref().unwrap_or(&cg).callees_of(test_node) {
            if is_executable_forward_edge(&edge.kind) && seen_nodes.insert(edge.to) {
                queue.push_back(edge.to);
            }
        }
        let mut seen_unresolved: HashSet<String> = entry
            .unresolved_calls
            .iter()
            .map(|unresolved| unresolved.name.identifier_key())
            .collect();

        while let Some(node) = queue.pop_front() {
            let Some(info) = cg.node_info(node) else {
                continue;
            };
            let kind = match &insight.graph[petgraph::graph::NodeIndex::new(node.0)] {
                InsightNode::Procedure { object_kind, .. }
                | InsightNode::Event { object_kind, .. }
                | InsightNode::Subscriber { object_kind, .. } => *object_kind,
                InsightNode::Object { kind, .. } => *kind,
            };
            let key = ProcKey::new(kind, &info.object, &info.name);
            let definitions = proc_by_key.get(&key).map(Vec::as_slice).unwrap_or_default();
            match definitions {
                [definition] if definition.is_test => {}
                [definition] => {
                    covered_keys.insert(key.clone());
                    if seen_covered.insert(key.clone()) {
                        entry.covers.push(CoveredProcedure {
                            name: definition.name.clone(),
                            object: definition.object.clone(),
                            file: definition.file.clone(),
                            line: definition.line,
                        });
                    }
                }
                [] if info.name.eq_ignore_ascii_case("OnRun") => {
                    // Triggers are executable graph nodes but are not
                    // `procedure_declaration`s in the source procedure table.
                    covered_keys.insert(key.clone());
                    if seen_covered.insert(key.clone()) {
                        entry.covers.push(CoveredProcedure {
                            name: info.name.clone(),
                            object: info.object.clone(),
                            file: String::new(),
                            line: 0,
                        });
                    }
                }
                [] => {}
                many => {
                    if seen_unresolved.insert(info.name.identifier_key()) {
                        entry.unresolved_calls.push(UnresolvedCoverageCall {
                            name: info.name.clone(),
                            candidates: many
                                .iter()
                                .map(|definition| {
                                    format!("{}:{}:{}", definition.object, definition.file, definition.line)
                                })
                                .collect(),
                            reason: "multiple overload declarations share this graph target; no overload was credited"
                                .to_string(),
                        });
                    }
                    // Every overload contributes edges to this node.
                    continue;
                }
            }

            for edge in cg.callees_of(node) {
                if is_executable_forward_edge(&edge.kind) && seen_nodes.insert(edge.to) {
                    queue.push_back(edge.to);
                }
            }
        }
        entry.covers.sort_by(|left, right| {
            (&left.object, &left.name, left.line).cmp(&(&right.object, &right.name, right.line))
        });
        entry.unresolved_calls.sort_by(|left, right| {
            (&left.name, &left.candidates).cmp(&(&right.name, &right.candidates))
        });
    }
    Ok(())
}

fn is_executable_forward_edge(kind: &EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::DirectCall | EdgeKind::IndirectCall | EdgeKind::RecordTrigger
    )
}

fn find_procedure_node(
    insight: &al_insight::graph::InsightGraph,
    codeunit: &str,
    procedure: &str,
) -> Option<NodeId> {
    CallGraph::node_id_for(
        insight,
        &NodeKey::Procedure(
            ObjectKind::Codeunit,
            codeunit.identifier_key(),
            procedure.identifier_key(),
        ),
    )
}

fn collect_all_procedures(sources: &[crate::workspace_sources::WorkspaceSource]) -> Vec<ProcDef> {
    let mut result = Vec::new();

    for source_file in sources {
        let path = source_file.path.to_string_lossy().to_string();
        let source = source_file.text.as_bytes();
        // Per object declaration: a procedure used to be labelled with the
        // file's *first* object's name, so in a multi-object file every
        // `ProcKey`, `covers` and `untested` row named the wrong object.
        for object in &source_file.objects {
            let range = object.info.range;
            let Some(object_node) = source_file
                .tree
                .root_node()
                .descendant_for_byte_range(range.start_byte, range.end_byte)
            else {
                continue;
            };
            let is_test_cu = al_syntax::language_data::is_test_container_kind(&object.info.kind)
                && has_test_subtype(object_node, source);

            collect_procs_recursive(
                object_node,
                object.kind,
                source,
                &object.info.name,
                &path,
                is_test_cu,
                &mut result,
            );
        }
    }

    result
}

fn collect_procs_recursive(
    root: tree_sitter::Node,
    kind: ObjectKind,
    source: &[u8],
    object: &str,
    file: &str,
    in_test_codeunit: bool,
    result: &mut Vec<ProcDef>,
) {
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit {
            let node = cursor.node();
            if node.kind() == "procedure_declaration" {
                let is_local = has_local_modifier(node, source);
                let is_test = in_test_codeunit && has_framework_attribute(node, source);

                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(name) = name_node.utf8_text(source) {
                        // The declaration node starts at its first attribute,
                        // so a `[Test]` procedure's own node row is the
                        // attribute's line.
                        let line = al_syntax::procedure_keyword_row(node)
                            .unwrap_or_else(|| node.start_position().row)
                            as u32
                            + 1;
                        result.push(ProcDef {
                            kind,
                            name: al_syntax::clean_identifier(name),
                            object: object.to_string(),
                            file: file.to_string(),
                            line,
                            is_local,
                            is_test,
                        });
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

fn has_local_modifier(proc_node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = proc_node.walk();
    for child in proc_node.children(&mut cursor) {
        if child.kind() != "member_modifier" {
            continue;
        }
        let mut inner = child.walk();
        if child.children(&mut inner).any(|kw| kw.kind() == "kw_local") {
            return true;
        }
        if let Ok(text) = child.utf8_text(source) {
            if text.eq_ignore_ascii_case("local") {
                return true;
            }
        }
    }
    false
}

/// True when a declaration inside a test codeunit carries an attribute that
/// makes the test framework invoke it.
///
/// Not only `[Test]`: AL's test framework invokes a `[MessageHandler]`,
/// `[ConfirmHandler]`, `[ModalPageHandler]` and the rest by attribute, never by
/// a call. A handler has to be reachable by the framework, so it is not
/// `local`, and nothing calls it — which put every handler in a test suite into
/// the `untested` list as production code that cannot be covered by
/// construction.
fn has_framework_attribute(proc_node: tree_sitter::Node, source: &[u8]) -> bool {
    procedure_attributes(proc_node)
        .iter()
        .filter_map(|attribute| attribute.utf8_text(source).ok())
        .any(is_framework_invoked_attribute)
}

fn collect_coverage_from_tree<'a>(
    root: tree_sitter::Node<'a>,
    text: &'a str,
    codeunit_name: &str,
    proc_lookup: &HashMap<String, Vec<&ProcDef>>,
    proc_by_key: &HashMap<ProcKey, Vec<&ProcDef>>,
    coverage: &mut Vec<PendingEntry>,
    covered_keys: &mut HashSet<ProcKey>,
) {
    let source = text.as_bytes();
    let mut scope = None;
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit {
            let node = cursor.node();
            if node.kind() == "procedure_declaration" {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(raw_name) = name_node.utf8_text(source) {
                        let proc_name = raw_name.unquote_identifier();
                        if procedure_attributes(node)
                            .iter()
                            .filter_map(|attribute| attribute.utf8_text(source).ok())
                            .any(is_test_attribute)
                        {
                            let key = ProcKey::new(ObjectKind::Codeunit, codeunit_name, &proc_name);
                            let root_calls = proc_by_key
                                .get(&key)
                                .filter(|defs| defs.len() > 1)
                                .map(|_| {
                                    let scope =
                                        scope.get_or_insert_with(|| ObjectScope::new(root, text));
                                    Box::new(ProcedureCalls::from_node(node, scope))
                                });
                            let (called, unresolved_calls) = collect_called_identifiers(
                                node,
                                source,
                                codeunit_name,
                                proc_lookup,
                            );
                            let (seen_covered, covers): (HashSet<_>, Vec<_>) =
                                called.into_iter().unzip();
                            covered_keys.extend(seen_covered.iter().cloned());
                            coverage.push(PendingEntry {
                                root_calls,
                                seen_covered,
                                entry: TestCoverageEntry {
                                    codeunit: codeunit_name.to_string(),
                                    test_procedure: proc_name.to_string(),
                                    covers,
                                    unresolved_calls,
                                },
                            });
                        }
                    }
                }
                // Do not descend into procedure_declaration children.
                did_visit = true;
                continue;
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
}

fn collect_called_identifiers(
    node: tree_sitter::Node,
    source: &[u8],
    caller_object: &str,
    proc_lookup: &HashMap<String, Vec<&ProcDef>>,
) -> (
    Vec<(ProcKey, CoveredProcedure)>,
    Vec<UnresolvedCoverageCall>,
) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    let mut unresolved = Vec::new();
    collect_identifiers_recursive(
        node,
        source,
        caller_object,
        proc_lookup,
        &mut seen,
        &mut result,
        &mut unresolved,
    );
    (result, unresolved)
}

fn collect_identifiers_recursive(
    root: tree_sitter::Node,
    source: &[u8],
    caller_object: &str,
    proc_lookup: &HashMap<String, Vec<&ProcDef>>,
    seen: &mut HashSet<String>,
    result: &mut Vec<(ProcKey, CoveredProcedure)>,
    unresolved: &mut Vec<UnresolvedCoverageCall>,
) {
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit {
            let node = cursor.node();
            if matches!(node.kind(), "identifier" | "quoted_identifier")
                && is_bare_call_callee(node)
            {
                if let Ok(text) = node.utf8_text(source) {
                    let callee = al_syntax::clean_identifier(text);
                    let key = callee.identifier_key();
                    if seen.insert(key.clone()) {
                        if let Some(defs) = proc_lookup.get(&key) {
                            // Resolve scope before excluding framework methods.
                            // A recursive test call still binds to the test.
                            let in_caller = |definition: &ProcDef| {
                                definition.kind == ObjectKind::Codeunit
                                    && definition.object.is_identifier(caller_object)
                            };
                            let has_same_object =
                                defs.iter().any(|definition| in_caller(definition));
                            let candidates = defs
                                .iter()
                                .copied()
                                .filter(|definition| {
                                    if has_same_object {
                                        in_caller(definition)
                                    } else {
                                        !definition.is_test
                                    }
                                })
                                .collect::<Vec<_>>();
                            match candidates.as_slice() {
                                [definition] if definition.is_test => {}
                                [definition] => result.push((
                                    ProcKey::new(definition.kind, &definition.object, &definition.name),
                                    CoveredProcedure {
                                        name: definition.name.clone(),
                                        object: definition.object.clone(),
                                        file: definition.file.clone(),
                                        line: definition.line,
                                    },
                                )),
                                [] => {}
                                many => unresolved.push(UnresolvedCoverageCall {
                                    name: callee.clone(),
                                    candidates: many
                                        .iter()
                                        .map(|definition| {
                                            format!(
                                                "{}:{}:{}",
                                                definition.object,
                                                definition.file,
                                                definition.line
                                            )
                                        })
                                        .collect(),
                                    reason: "bare call matches multiple declarations; no candidate was credited"
                                        .to_string(),
                                }),
                            }
                        }
                    }
                }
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

/// True when an `identifier`/`quoted_identifier` node is the callee of a
/// parenthesised bare call — `DoWork(...)`.
///
/// tree-sitter-al has no single "call" node: a bare call is
/// `postfix_expression(primary_expression(name(identifier)), call_suffix)`.
///
/// Qualified calls (`Obj.DoWork()`, whose callee sits in a
/// `member_call_suffix`) are excluded on purpose. This pass resolves a callee
/// by name alone, and it cannot tell which object a receiver names, so
/// crediting one would be a coverage claim the analysis has not earned. The
/// call graph pass resolves receivers and covers those.
///
/// A parenthesis-less call (`DoWork;`) is also excluded: with no `call_suffix`
/// it is syntactically identical to a plain variable reference.
fn is_bare_call_callee(node: tree_sitter::Node) -> bool {
    let Some(name) = node.parent() else {
        return false;
    };
    if name.kind() != "name" {
        return false;
    }
    let Some(primary) = name.parent() else {
        return false;
    };
    if primary.kind() != "primary_expression" {
        return false;
    }
    let Some(postfix) = primary.parent() else {
        return false;
    };
    if postfix.kind() != "postfix_expression" {
        return false;
    }
    let mut cursor = postfix.walk();
    let has_call_suffix = postfix
        .children(&mut cursor)
        .any(|child| child.kind() == "call_suffix");
    has_call_suffix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_workspace_returns_empty_report() {
        let workspace = al_workspace::Workspace::new();
        let report = test_coverage(&workspace).unwrap();
        assert!(report.coverage.is_empty());
        assert!(report.untested.is_empty());
    }

    #[test]
    fn test_coverage_entry_serializes() {
        let entry = TestCoverageEntry {
            codeunit: "TestCU".to_string(),
            test_procedure: "TestSomething".to_string(),
            covers: vec![CoveredProcedure {
                name: "DoWork".to_string(),
                object: "MyCodeunit".to_string(),
                file: "MyCodeunit.al".to_string(),
                line: 10,
            }],
            unresolved_calls: Vec::new(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("testProcedure"));
        assert!(json.contains("TestSomething"));
        assert!(json.contains("DoWork"));
    }

    #[test]
    fn untested_procedure_serializes() {
        let p = UntestedProcedure {
            name: "PublicProc".to_string(),
            object: "Obj".to_string(),
            file: "Obj.al".to_string(),
            line: 5,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("PublicProc"));
    }

    #[test]
    fn coverage_report_serializes() {
        let report = CoverageReport {
            coverage: Vec::new(),
            untested: Vec::new(),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("coverage"));
        assert!(json.contains("untested"));
    }

    use std::path::PathBuf;

    fn workspace_with(files: &[(&str, &str)]) -> al_workspace::Workspace {
        let ws = al_workspace::Workspace::new();
        for (name, content) in files {
            ws.file_index
                .add_file(PathBuf::from(name), content.to_string());
        }
        ws
    }

    const PROD_CU: &str = r#"codeunit 50100 "Prod CU"
{
    procedure PublicProc()
    begin
    end;

    local procedure HelperProc()
    begin
    end;
}"#;

    const TEST_CU: &str = r#"codeunit 50101 "Test CU"
{
    Subtype = Test;

    [Test]
    procedure TestPublicProc()
    begin
        PublicProc();
    end;

    procedure SetupHelper()
    begin
    end;
}"#;

    #[test]
    fn test_codeunit_yields_coverage_entry_and_excludes_test_procs_from_untested() {
        let ws = workspace_with(&[("/src/Test.al", TEST_CU)]);
        let report = test_coverage(&ws).unwrap();

        assert_eq!(report.coverage.len(), 1, "one [Test] proc => one entry");
        let entry = &report.coverage[0];
        assert_eq!(entry.codeunit, "Test CU");
        assert_eq!(entry.test_procedure, "TestPublicProc");

        assert!(
            !report
                .untested
                .iter()
                .any(|u| u.name.eq_ignore_ascii_case("TestPublicProc")),
            "[Test] procedures are not production code and must not be untested"
        );

        // SetupHelper is a plain (non-[Test]) public proc inside a test
        // codeunit; the is_test gating is attribute-based, so it counts as
        // public production code and surfaces as untested.
        assert!(
            report.untested.iter().any(|u| u.name == "SetupHelper"),
            "non-[Test] helper in a test codeunit counts as untested production"
        );
    }

    #[test]
    fn untested_lists_public_excludes_local() {
        let ws = workspace_with(&[("/src/Prod.al", PROD_CU)]);
        let report = test_coverage(&ws).unwrap();

        assert!(
            report.coverage.is_empty(),
            "a workspace with no Subtype=Test codeunit yields no coverage"
        );

        let names: Vec<&str> = report.untested.iter().map(|u| u.name.as_str()).collect();
        assert!(
            names.contains(&"PublicProc"),
            "public proc with no coverage must be untested, got {names:?}"
        );
        assert!(
            !names.contains(&"HelperProc"),
            "local procedures must be excluded from untested, got {names:?}"
        );

        // Line number is 1-based: `procedure PublicProc()` is on source line 3.
        let pub_entry = report
            .untested
            .iter()
            .find(|u| u.name == "PublicProc")
            .expect("PublicProc present");
        assert_eq!(pub_entry.line, 3, "1-based line of PublicProc declaration");
        assert_eq!(pub_entry.object, "Prod CU");
        assert_eq!(pub_entry.file, "/src/Prod.al");
    }

    #[test]
    fn non_codeunit_object_skipped_for_coverage_but_procs_collected() {
        let table = r#"table 50200 "My Table"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
    }

    procedure Recalculate()
    begin
    end;
}"#;
        let ws = workspace_with(&[("/src/MyTable.al", table)]);
        let report = test_coverage(&ws).unwrap();

        assert!(report.coverage.is_empty(), "tables produce no coverage");
        assert!(
            report
                .untested
                .iter()
                .any(|u| u.name == "Recalculate" && u.object == "My Table"),
            "public table procedures are collected as untested production code"
        );
    }

    #[test]
    fn normal_codeunit_not_treated_as_test() {
        let normal = r#"codeunit 50300 "Normal CU"
{
    [Test]
    procedure LooksLikeTest()
    begin
    end;
}"#;
        let ws = workspace_with(&[("/src/Normal.al", normal)]);
        let report = test_coverage(&ws).unwrap();

        assert!(
            report.coverage.is_empty(),
            "no Subtype=Test => not a test codeunit => no coverage"
        );
        // Because the codeunit is not a test codeunit, is_test is false, so the
        // public procedure is reported as untested production code.
        assert!(
            report.untested.iter().any(|u| u.name == "LooksLikeTest"),
            "a [Test] proc in a NON-test codeunit is still untested production"
        );
    }

    #[test]
    fn test_codeunit_without_test_procs_yields_no_coverage() {
        let cu = r#"codeunit 50400 "Empty Test CU"
{
    Subtype = Test;

    procedure JustAHelper()
    begin
    end;
}"#;
        let ws = workspace_with(&[("/src/EmptyTest.al", cu)]);
        let report = test_coverage(&ws).unwrap();
        assert!(
            report.coverage.is_empty(),
            "test codeunit with zero [Test] procs => no coverage entries"
        );
    }

    #[test]
    fn multiple_test_codeunits_each_contribute_entries() {
        let cu_a = r#"codeunit 50500 "Test A"
{
    Subtype = Test;
    [Test]
    procedure TA()
    begin
    end;
}"#;
        let cu_b = r#"codeunit 50501 "Test B"
{
    Subtype = Test;
    [Test]
    procedure TB1()
    begin
    end;
    [Test]
    procedure TB2()
    begin
    end;
}"#;
        let ws = workspace_with(&[("/src/A.al", cu_a), ("/src/B.al", cu_b)]);
        let report = test_coverage(&ws).unwrap();

        assert_eq!(report.coverage.len(), 3, "1 + 2 [Test] procedures");
        let from_b = report
            .coverage
            .iter()
            .filter(|e| e.codeunit == "Test B")
            .count();
        assert_eq!(from_b, 2, "both Test B procedures carry the right codeunit");
    }

    /// Parse `src`, find the `procedure_declaration` named `proc`, and run the
    /// direct pass over it against `procs`.
    fn direct_pass(
        src: &str,
        proc: &str,
        caller_object: &str,
        procs: &[ProcDef],
    ) -> (Vec<CoveredProcedure>, Vec<UnresolvedCoverageCall>) {
        let result = al_syntax::AlParser::parse_quick(src);
        let tree = result.tree;
        let source = src.as_bytes();

        let mut lookup: HashMap<String, Vec<&ProcDef>> = HashMap::new();
        for definition in procs {
            lookup
                .entry(definition.name.to_lowercase())
                .or_default()
                .push(definition);
        }

        let mut cursor = tree.root_node().walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "procedure_declaration"
                && node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .is_some_and(|name| al_syntax::clean_identifier(name) == proc)
            {
                let (called, unresolved) =
                    collect_called_identifiers(node, source, caller_object, &lookup);
                return (
                    called.into_iter().map(|(_, procedure)| procedure).collect(),
                    unresolved,
                );
            }
            for child in node.named_children(&mut cursor) {
                stack.push(child);
            }
        }
        panic!("procedure '{proc}' not found in fixture");
    }

    fn prod_proc(object: &str, name: &str, line: u32) -> ProcDef {
        ProcDef {
            kind: ObjectKind::Codeunit,
            name: name.to_string(),
            object: object.to_string(),
            file: format!("/src/{object}.al"),
            line,
            is_local: false,
            is_test: false,
        }
    }

    /// AL's test framework invokes a handler by attribute, never by a call, so
    /// a handler is not `local` and nothing calls it. It used to land in
    /// `untested` on every run, alongside `[TestInitialize]` and
    /// `[TestCleanup]`.
    #[test]
    fn test_handlers_are_not_reported_as_untested_production_code() {
        let ws = workspace_with(&[(
            "/src/Tests.al",
            r#"codeunit 50100 "My Tests"
{
    Subtype = Test;

    [Test]
    procedure TestOne()
    begin
    end;

    [MessageHandler]
    procedure HandleMessage(Message: Text)
    begin
    end;

    [ConfirmHandler]
    procedure HandleConfirm(Question: Text; var Reply: Boolean)
    begin
    end;

    [ModalPageHandler]
    procedure HandleModalPage(var Page: TestPage "Some Page")
    begin
    end;

    [TestInitialize]
    procedure Init()
    begin
    end;

    [TestCleanup]
    procedure Cleanup()
    begin
    end;

    procedure PlainHelper()
    begin
    end;
}"#,
        )]);

        let report = test_coverage(&ws).unwrap();
        let untested: Vec<&str> = report
            .untested
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(
            untested,
            vec!["PlainHelper"],
            "only the plain helper is production code"
        );
    }

    #[test]
    fn direct_pass_credits_a_uniquely_named_bare_call() {
        let src = r#"codeunit 50600 "Test X"
{
    Subtype = Test;
    [Test]
    procedure T1()
    begin
        DoThing();
    end;
}"#;
        let (covered, unresolved) =
            direct_pass(src, "T1", "Test X", &[prod_proc("Prod CU", "DoThing", 12)]);
        assert_eq!(
            covered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["DoThing"],
            "a bare call to a uniquely named production procedure is credited"
        );
        assert_eq!(covered[0].object, "Prod CU");
        assert_eq!(covered[0].line, 12);
        assert!(unresolved.is_empty());
    }

    #[test]
    fn direct_pass_reports_an_ambiguous_bare_call_as_unresolved() {
        let src = r#"codeunit 50601 "Test Y"
{
    Subtype = Test;
    [Test]
    procedure T1()
    begin
        Post();
    end;
}"#;
        let (covered, unresolved) = direct_pass(
            src,
            "T1",
            "Test Y",
            &[
                prod_proc("Sales CU", "Post", 5),
                prod_proc("Purch CU", "Post", 9),
            ],
        );
        assert!(
            covered.is_empty(),
            "an ambiguous bare call is never credited"
        );
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].name, "Post");
        assert_eq!(unresolved[0].candidates.len(), 2);
        assert!(unresolved[0].reason.contains("multiple declarations"));
    }

    #[test]
    fn direct_pass_prefers_a_same_object_declaration() {
        let src = r#"codeunit 50602 "Test Z"
{
    Subtype = Test;
    [Test]
    procedure T1()
    begin
        Helper();
    end;
}"#;
        let (covered, unresolved) = direct_pass(
            src,
            "T1",
            "Test Z",
            &[
                prod_proc("Other CU", "Helper", 3),
                prod_proc("Test Z", "Helper", 40),
            ],
        );
        assert!(unresolved.is_empty());
        assert_eq!(covered.len(), 1);
        assert_eq!(covered[0].object, "Test Z");
    }

    #[test]
    fn direct_pass_ignores_qualified_calls_and_arguments() {
        let src = r#"codeunit 50603 "Test Q"
{
    Subtype = Test;
    [Test]
    procedure T1()
    var
        Helper: Codeunit "Prod CU";
        Total: Decimal;
    begin
        Helper.DoThing();
        Compute(Total);
    end;
}"#;
        let (covered, _) = direct_pass(
            src,
            "T1",
            "Test Q",
            &[
                prod_proc("Prod CU", "DoThing", 12),
                prod_proc("Prod CU", "Compute", 20),
                prod_proc("Prod CU", "Total", 30),
            ],
        );
        assert_eq!(
            covered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["Compute"],
            "a receiver-qualified call is left to the call graph pass, and an \
             argument identifier is not a call"
        );
    }

    #[test]
    fn has_local_modifier_detects_local_keyword() {
        let src = r#"codeunit 50700 "Y"
{
    procedure Public()
    begin
    end;

    local procedure Private()
    begin
    end;
}"#;
        let result = al_syntax::AlParser::parse_quick(src);
        let tree = result.tree;
        let source = src.as_bytes();

        let mut cursor = tree.root_node().walk();
        let mut stack = vec![tree.root_node()];
        let mut public_is_local = None;
        let mut private_is_local = None;
        while let Some(node) = stack.pop() {
            if node.kind() == "procedure_declaration" {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(name) = name_node.utf8_text(source) {
                        let is_local = has_local_modifier(node, source);
                        match name {
                            "Public" => public_is_local = Some(is_local),
                            "Private" => private_is_local = Some(is_local),
                            _ => {}
                        }
                    }
                }
            }
            for child in node.named_children(&mut cursor) {
                stack.push(child);
            }
        }
        assert_eq!(public_is_local, Some(false), "plain procedure is not local");
        assert_eq!(private_is_local, Some(true), "local procedure is local");
    }

    // ---- indirect-dispatch coverage --------------------------------

    #[test]
    fn coverage_credits_interface_dispatch_to_implementor() {
        let iface = r#"interface IFoo
{
    procedure Bar()
}"#;
        let impl_a = r#"codeunit 50101 "Impl A" implements "IFoo"
{
    procedure Bar()
    begin
    end;
}"#;
        let test_cu = r#"codeunit 50100 "Dispatch Test"
{
    Subtype = Test;

    [Test]
    procedure TestDispatch()
    var
        Foo: Interface "IFoo";
    begin
        Foo.Bar();
    end;
}"#;
        let ws = workspace_with(&[
            ("/ws/IFoo.Interface.al", iface),
            ("/ws/ImplA.Codeunit.al", impl_a),
            ("/ws/DispatchTest.Codeunit.al", test_cu),
        ]);
        let report = test_coverage(&ws).unwrap();

        let entry = report
            .coverage
            .iter()
            .find(|e| e.test_procedure == "TestDispatch")
            .expect("TestDispatch coverage entry");
        assert!(
            entry
                .covers
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case("Bar") && c.object == "Impl A"),
            "interface dispatch must credit Impl A.Bar as covered, got {:?}",
            entry.covers
        );
        // And the now-covered implementor must not appear as untested.
        assert!(
            !report
                .untested
                .iter()
                .any(|u| u.name.eq_ignore_ascii_case("Bar")),
            "indirectly-covered Bar must not be reported untested"
        );
    }

    #[test]
    fn qualified_same_named_calls_credit_only_the_resolved_object_and_transitive_callee() {
        let target = r#"codeunit 50101 "Target A"
{
    procedure Shared()
    begin
        Helper();
    end;

    procedure Helper()
    begin
    end;
}"#;
        let other = r#"codeunit 50102 "Target B"
{
    procedure Shared()
    begin
    end;
}"#;
        let test_cu = r#"codeunit 50100 "Qualified Test"
{
    Subtype = Test;

    [Test]
    procedure TestQualified()
    var
        Target: Codeunit "Target A";
    begin
        Target.Shared();
    end;
}"#;
        let ws = workspace_with(&[
            ("/ws/TargetA.Codeunit.al", target),
            ("/ws/TargetB.Codeunit.al", other),
            ("/ws/QualifiedTest.Codeunit.al", test_cu),
        ]);
        let report = test_coverage(&ws).unwrap();
        let entry = report
            .coverage
            .iter()
            .find(|entry| entry.test_procedure == "TestQualified")
            .expect("TestQualified coverage entry");

        assert!(
            entry.unresolved_calls.is_empty(),
            "{:?}",
            entry.unresolved_calls
        );
        assert!(entry
            .covers
            .iter()
            .any(|covered| covered.object == "Target A" && covered.name == "Shared"));
        assert!(
            entry
                .covers
                .iter()
                .any(|covered| covered.object == "Target A" && covered.name == "Helper"),
            "transitive same-object call must be reachable: {:?}",
            entry.covers
        );
        assert!(
            !entry
                .covers
                .iter()
                .any(|covered| covered.object == "Target B"),
            "same-named method in another object must not receive false coverage"
        );
        assert!(report
            .untested
            .iter()
            .any(|procedure| procedure.object == "Target B" && procedure.name == "Shared"));
    }

    #[test]
    fn recursive_test_keeps_quoted_helper_reachability_without_crediting_its_namesake() {
        let ws = workspace_with(&[
            (
                "/ws/Recursive.Table.al",
                r#"table 50100 "Recursive Tests"
{
    fields
    {
        field(1; Id; Integer) { }
    }

    procedure "Call Target"()
    begin
    end;

    procedure CheckResult()
    begin
    end;
}"#,
            ),
            (
                "/ws/Tests.Codeunit.al",
                r#"codeunit 50100 "Recursive Tests"
{
    Subtype = Test;
    var
        Entered: Boolean;

    [Test]
    procedure CheckResult()
    begin
        if not Entered then begin
            Entered := true;
            CheckResult();
        end;
        "Call Target"();
    end;

    procedure CheckResult(Value: Integer)
    var
        Other: Codeunit "Target B";
    begin
        Other."Shared Action"();
    end;

    local procedure "Call Target"()
    var
        Target: Codeunit "Target A";
    begin
        Target."Shared Action"();
    end;
}"#,
            ),
            (
                "/ws/A.Codeunit.al",
                r#"codeunit 50101 "Target A"
{
    procedure "Shared Action"()
    begin
    end;
}"#,
            ),
            (
                "/ws/B.Codeunit.al",
                r#"codeunit 50102 "Target B"
{
    procedure CheckResult()
    begin
    end;

    procedure "Shared Action"()
    begin
    end;
}"#,
            ),
        ]);
        let report = test_coverage(&ws).unwrap();
        assert_eq!(report.coverage.len(), 1);
        let entry = &report.coverage[0];
        assert_eq!(entry.test_procedure, "CheckResult");
        assert_eq!(entry.unresolved_calls.len(), 1);
        assert_eq!(entry.unresolved_calls[0].name, "CheckResult");
        assert_eq!(entry.unresolved_calls[0].candidates.len(), 2);
        assert!(entry.unresolved_calls[0]
            .candidates
            .iter()
            .all(|candidate| candidate.contains("Tests.Codeunit.al")));
        assert!(report
            .untested
            .iter()
            .any(|p| p.file.ends_with("Tests.Codeunit.al") && p.name == "CheckResult"));
        assert_eq!(
            entry
                .covers
                .iter()
                .map(|p| (p.object.as_str(), p.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Recursive Tests", "Call Target"),
                ("Target A", "Shared Action")
            ]
        );
        assert!(entry.covers[0].file.ends_with("Tests.Codeunit.al"));
        let mut untested: Vec<_> = report
            .untested
            .iter()
            .map(|p| (p.object.as_str(), p.name.as_str()))
            .collect();
        untested.sort_unstable();
        assert_eq!(
            untested,
            [
                ("Recursive Tests", "Call Target"),
                ("Recursive Tests", "CheckResult"), // table
                ("Recursive Tests", "CheckResult"), // unused codeunit overload
                ("Target B", "CheckResult"),
                ("Target B", "Shared Action"),
            ]
        );
    }

    #[test]
    fn overloaded_graph_target_is_reported_unresolved_and_not_credited() {
        let target = r#"codeunit 50101 "Overloaded Target"
{
    procedure Shared(Value: Integer)
    begin
    end;

    procedure Shared(Value: Text)
    begin
        OnlyFromText();
    end;

    procedure OnlyFromText()
    begin
    end;
}"#;
        let test_cu = r#"codeunit 50100 "Overload Test"
{
    Subtype = Test;

    [Test]
    procedure TestOverload()
    var
        Target: Codeunit "Overloaded Target";
    begin
        Target.Shared(1);
    end;
}"#;
        let ws = workspace_with(&[
            ("/ws/Overloaded.Codeunit.al", target),
            ("/ws/OverloadTest.Codeunit.al", test_cu),
        ]);
        let report = test_coverage(&ws).unwrap();
        let entry = report
            .coverage
            .iter()
            .find(|entry| entry.test_procedure == "TestOverload")
            .expect("TestOverload coverage entry");

        assert!(
            !entry
                .covers
                .iter()
                .any(|covered| covered.object == "Overloaded Target" && covered.name == "Shared"),
            "an unresolved overload must not be falsely credited"
        );
        assert!(
            report.untested.iter().any(|p| p.name == "OnlyFromText"),
            "an ambiguous graph node must not leak its overloads' callees"
        );
        let unresolved = entry
            .unresolved_calls
            .iter()
            .find(|call| call.name == "Shared")
            .expect("overload ambiguity must be explicit");
        assert_eq!(unresolved.candidates.len(), 2);
        assert_eq!(
            report
                .untested
                .iter()
                .filter(|procedure| {
                    procedure.object == "Overloaded Target" && procedure.name == "Shared"
                })
                .count(),
            2,
            "both overload declarations remain uncredited"
        );
    }

    #[test]
    fn coverage_credits_codeunit_run_to_onrun() {
        let worker = r#"codeunit 50201 "Worker CU"
{
    trigger OnRun()
    begin
    end;
}"#;
        let test_cu = r#"codeunit 50200 "Run Test"
{
    Subtype = Test;

    [Test]
    procedure TestRun()
    begin
        Codeunit.Run(Codeunit::"Worker CU");
    end;
}"#;
        let ws = workspace_with(&[
            ("/ws/Worker.Codeunit.al", worker),
            ("/ws/RunTest.Codeunit.al", test_cu),
        ]);
        let report = test_coverage(&ws).unwrap();

        let entry = report
            .coverage
            .iter()
            .find(|e| e.test_procedure == "TestRun")
            .expect("TestRun coverage entry");
        assert!(
            entry
                .covers
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case("OnRun") && c.object == "Worker CU"),
            "Codeunit.Run must credit Worker CU.OnRun, got {:?}",
            entry.covers
        );
    }
}
