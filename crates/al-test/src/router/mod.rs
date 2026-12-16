//! Static-analysis router for selecting an AL test backend.
//!
//! Decides which `TestSession` backend a discovered test should run on:
//! the local Rust interpreter, the interpreter + mock record store, or
//! the live BC dev API. The router is **conservative by design**: when
//! in doubt it routes UP toward the more capable backend. False
//! positives (routing a pure-logic test to live BC) are tolerable —
//! correctness is preserved, just slower. False negatives (routing a
//! DB-touching test to the empty interpreter) are NOT tolerable — the
//! interpreter would silently miss DB operations.
//!
//! The classifier walks each test procedure's reachable call-graph
//! plus its own AST and looks for disqualifying signals:
//!
//! * Record CRUD (`Insert`/`Modify`/`Delete`/`Validate`) — needs the
//!   mock record store.
//! * `HttpClient`-typed variables, `Page.RunModal`, `TestPage`, `Report`
//!   construction, `XmlPort` use — requires mocks not currently available.
//! * `Commit` / `Rollback` — requires transaction semantics.
//! * `Codeunit.Run` / `CODEUNIT.RUN` — polymorphic dispatch; even with
//!   a literal argument, the called codeunit's body may touch DB.
//! * Event subscribers whose source body is in the workspace or embedded in a
//!   loaded `.app` are followed; genuinely source-free package procedures
//!   without a native stub force `LiveBc`.
//!
//! Anything outside the safe-list routes to `LiveBc`.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use al_analysis::queries::tests::TestCodeunit;
use al_insight::graph::NodeKey;
use al_insight::index::{CallGraph, EdgeKind, NodeId};
use al_symbols::ObjectKind;
use al_workspace::Workspace;

// "Which tests must I re-run after changing these files?" is answered by
// **call-graph reachability**: a test is affected iff it transitively calls a
// procedure/event of a changed object (not merely because its own file
// changed). The implementation lives in `al_analysis::queries::tests` because
// it needs the insight call graph; it is re-exported here so the test engine is
// the single entry point for both *routing* (which backend) and *selection*
// (which tests). [`affected_tests_detailed`] reports [`AffectedMode`] so output
// stays honest about whether the graph path ran or it fell back to file-name
// matching.
pub use al_analysis::queries::tests::{
    affected_tests, affected_tests_detailed, AffectedMode, AffectedTest, AffectedTestsResult,
};

#[derive(Debug, thiserror::Error)]
pub enum RoutingError {
    #[error(transparent)]
    TestQuery(#[from] al_analysis::queries::tests::TestQueryError),
    #[error(transparent)]
    CallGraph(#[from] al_workspace::CallGraphBuildError),
    #[error(transparent)]
    SourceGraph(#[from] al_insight::calls::SourceGraphError),
    #[error("test codeunit source '{}' is absent from the workspace object index", path.display())]
    MissingObjectInfo { path: PathBuf },
    #[error("test codeunit source '{}' has unsupported object kind '{kind}'", path.display())]
    InvalidObjectKind { path: PathBuf, kind: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingDecision {
    /// Pure-logic — runs on the Rust interpreter alone.
    Interp,
    /// DB-touching test — runs locally on the interpreter with an isolated
    /// in-memory record store. Only workspace-defined tables and the supported
    /// record/FlowField subset are eligible; unsupported platform semantics
    /// remain `LiveBc`.
    InterpRecord,
    /// Anything risky / not yet supported — runs against live BC.
    LiveBc,
}

impl RoutingDecision {
    /// Stable string form for wire serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            RoutingDecision::Interp => "interp",
            RoutingDecision::InterpRecord => "interpRecord",
            RoutingDecision::LiveBc => "liveBc",
        }
    }

    /// Whether a test with this decision **actually executes locally** today
    /// (pure Rust interpreter, no Business Central server contact).
    ///
    /// Both interpreter tiers run locally; `LiveBc` requires an external
    /// runtime.
    pub fn runs_locally(self) -> bool {
        matches!(
            self,
            RoutingDecision::Interp | RoutingDecision::InterpRecord
        )
    }

    /// One-line, user-facing description of where a test with this decision
    /// *actually* runs today. Surfaced by `al-explorer
    /// test-classify` so the routing surface stays honest.
    pub fn execution_note(self) -> &'static str {
        match self {
            RoutingDecision::Interp => "runs locally on the Rust interpreter",
            RoutingDecision::InterpRecord => "runs locally with the in-memory record runtime",
            RoutingDecision::LiveBc => "routes to live BC",
        }
    }
}

/// Reasons the classifier elected a particular decision. Useful for the
/// `tests.classify` daemon endpoint and for debugging routing surprises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingReason {
    /// Human-readable phrase ("calls Insert on Customer", ...).
    pub message: String,
    /// File path where the disqualifying call appears, if any.
    pub file: Option<String>,
    /// Line number of the disqualifying call, if available.
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifyResult {
    pub codeunit_id: i32,
    pub codeunit_name: String,
    pub method_name: String,
    pub decision: RoutingDecision,
    /// All disqualifying signals encountered. Empty for `Interp`.
    pub reasons: Vec<RoutingReason>,
}

#[derive(Debug, Clone)]
struct ProcedureLocation {
    file: PathBuf,
    object: String,
    name: String,
    /// `SingleInstance = true` with globals: its state outlives a test on
    /// BC, where the local runner starts every test afresh.
    single_instance_state: bool,
}

/// The workspace's procedures by lowercased `(object, procedure)`, and the
/// table relations a rename follows.
#[derive(Debug)]
struct ProcedureCatalog {
    procedures: HashMap<(String, String), ProcedureLocation>,
    relations: al_runtime::interpreter::records::RelationIndex,
}

impl ProcedureCatalog {
    fn get(&self, key: &(String, String)) -> Option<&ProcedureLocation> {
        self.procedures.get(key)
    }

    fn contains_key(&self, key: &(String, String)) -> bool {
        self.procedures.contains_key(key)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LocalHandlerSupport {
    message: bool,
    confirm: bool,
    str_menu: bool,
    hyperlink: bool,
}

impl LocalHandlerSupport {
    fn supports(self, operation: &str) -> bool {
        match operation.to_ascii_lowercase().as_str() {
            "message" => self.message,
            "confirm" => self.confirm,
            "strmenu" => self.str_menu,
            "hyperlink" => self.hyperlink,
            _ => false,
        }
    }
}

const PLATFORM_TYPES: &[&str] = &[
    "httpclient",
    "httprequestmessage",
    "httpresponsemessage",
    "testpage",
    "testrequestpage",
    "recordref",
    "fieldref",
    "session",
    "notification",
];

const PLATFORM_GLOBALS: &[&str] = &[
    "commit",
    "rollback",
    "startsession",
    "starttask",
    "report",
    "xmlport",
    "page",
];

/// The general call graph includes package calls. Routing needs only the
/// workspace edges and a catalog built from the same source generation.
struct RoutingInputs {
    insight: std::sync::Arc<al_insight::graph::InsightGraph>,
    graph: CallGraph,
    catalog: ProcedureCatalog,
}

fn routing_inputs(workspace: &Workspace) -> Result<std::sync::Arc<RoutingInputs>, RoutingError> {
    workspace.cached_project_pass("test_routing", || {
        let started = std::time::Instant::now();
        let (insight, cached_graph) = workspace.get_or_build_call_graph()?;
        let insight_us = started.elapsed().as_micros() as u64;
        let nodes = std::time::Instant::now();
        let mut graph = match cached_graph.as_ref() {
            Some(graph) => graph.with_shared_nodes(&insight),
            None => CallGraph::build_from_insight(&insight),
        };
        drop(cached_graph);
        let nodes_us = nodes.elapsed().as_micros() as u64;
        let edges = std::time::Instant::now();
        let rows = workspace.workspace_call_rows(&insight)?;
        al_insight::calls::resolve_all_call_edges_from_rows(
            rows.iter().flat_map(|file| file.iter()),
            &mut graph,
        )?;
        let edges_us = edges.elapsed().as_micros() as u64;
        let building = std::time::Instant::now();
        let catalog = build_procedure_catalog(workspace);
        tracing::debug!(
            insight_us,
            nodes_us,
            edges_us,
            catalog_us = building.elapsed().as_micros() as u64,
            "built test routing inputs"
        );
        Ok(RoutingInputs {
            insight,
            graph,
            catalog,
        })
    })
}

/// Classify every discovered test in the workspace using the fully-resolved
/// workspace call/event graph and syntax nodes from every reachable body.
pub fn classify_all(workspace: &Workspace) -> Result<Vec<ClassifyResult>, RoutingError> {
    let codeunits = al_analysis::queries::tests::discover_tests(workspace)?;
    classify_codeunits(workspace, &codeunits)
}

/// Classify a known set of test codeunits (so callers that already
/// computed `discover_tests` don't pay for it twice).
pub fn classify_codeunits(
    workspace: &Workspace,
    codeunits: &[impl std::borrow::Borrow<TestCodeunit>],
) -> Result<Vec<ClassifyResult>, RoutingError> {
    let started = std::time::Instant::now();
    let inputs = routing_inputs(workspace)?;
    let router_us = started.elapsed().as_micros() as u64;
    let RoutingInputs {
        insight,
        graph,
        catalog,
    } = inputs.as_ref();
    let classifying = std::time::Instant::now();
    let mut out = Vec::new();
    for cu in codeunits {
        let cu: &TestCodeunit = cu.borrow();
        let codeunit_start = out.len();
        // Tests live only in codeunits. The file's first object may be a
        // table the test codeunit follows, which made every test "absent
        // from the call graph".
        let kind = ObjectKind::Codeunit;
        for proc in &cu.tests {
            let (handler_support, handler_reasons) = local_handler_support(workspace, cu, proc);
            let key =
                NodeKey::Procedure(kind, cu.name.identifier_key(), proc.name.identifier_key());
            let Some(root) = CallGraph::node_id_for(insight, &key) else {
                out.push(conservative_result(
                    cu,
                    proc,
                    "test procedure is absent from the resolved call graph",
                ));
                continue;
            };
            let (mut decision, mut reasons) =
                classify_reachable(workspace, (graph, insight), catalog, root, handler_support);
            for reason in handler_reasons {
                decision = RoutingDecision::LiveBc;
                push_reason(&mut reasons, reason);
            }
            for lifecycle in cu.test_initializers.iter().chain(&cu.test_cleanups) {
                let lifecycle_key = NodeKey::Procedure(
                    kind,
                    cu.name.identifier_key(),
                    lifecycle.name.identifier_key(),
                );
                let Some(lifecycle_root) = CallGraph::node_id_for(insight, &lifecycle_key) else {
                    decision = RoutingDecision::LiveBc;
                    push_reason(
                        &mut reasons,
                        RoutingReason {
                            message: format!(
                                "lifecycle procedure '{}' is absent from the resolved call graph",
                                lifecycle.name
                            ),
                            file: Some(cu.file.clone()),
                            line: Some(lifecycle.line),
                        },
                    );
                    continue;
                };
                let (lifecycle_decision, lifecycle_reasons) = classify_reachable(
                    workspace,
                    (graph, insight),
                    catalog,
                    lifecycle_root,
                    handler_support,
                );
                decision = decision.max(lifecycle_decision);
                for reason in lifecycle_reasons {
                    push_reason(&mut reasons, reason);
                }
            }
            for handler in &proc.handler_functions {
                let handler_key =
                    NodeKey::Procedure(kind, cu.name.identifier_key(), handler.identifier_key());
                let Some(handler_root) = CallGraph::node_id_for(insight, &handler_key) else {
                    decision = RoutingDecision::LiveBc;
                    push_reason(
                        &mut reasons,
                        RoutingReason {
                            message: format!(
                                "configured handler procedure '{handler}' is absent from the resolved call graph"
                            ),
                            file: Some(cu.file.clone()),
                            line: Some(proc.line),
                        },
                    );
                    continue;
                };
                let (handler_decision, handler_reasons) = classify_reachable(
                    workspace,
                    (graph, insight),
                    catalog,
                    handler_root,
                    handler_support,
                );
                decision = decision.max(handler_decision);
                for reason in handler_reasons {
                    push_reason(&mut reasons, reason);
                }
            }
            out.push(ClassifyResult {
                codeunit_id: cu.id,
                codeunit_name: cu.name.clone(),
                method_name: proc.name.clone(),
                decision,
                reasons,
            });
        }
        let codeunit_decision = out[codeunit_start..]
            .iter()
            .fold(RoutingDecision::Interp, |decision, result| {
                decision.max(result.decision)
            });
        for result in &mut out[codeunit_start..] {
            if result.decision != codeunit_decision {
                result.decision = codeunit_decision;
                push_reason(
                    &mut result.reasons,
                    RoutingReason {
                        message: format!(
                            "another test in codeunit '{}' requires {}; shared globals and codeunit lifecycle keep every method on one backend",
                            cu.name,
                            codeunit_decision.as_str()
                        ),
                        file: Some(cu.file.clone()),
                        line: cu
                            .tests
                            .iter()
                            .find(|test| test.name.is_identifier(&result.method_name))
                            .map(|test| test.line),
                    },
                );
            }
        }
    }
    tracing::debug!(
        router_us,
        classify_us = classifying.elapsed().as_micros() as u64,
        "classified tests"
    );
    Ok(out)
}

fn conservative_result(
    cu: &TestCodeunit,
    proc: &al_analysis::queries::tests::TestProcedure,
    message: &str,
) -> ClassifyResult {
    ClassifyResult {
        codeunit_id: cu.id,
        codeunit_name: cu.name.clone(),
        method_name: proc.name.clone(),
        decision: RoutingDecision::LiveBc,
        reasons: vec![RoutingReason {
            message: message.to_string(),
            file: Some(cu.file.clone()),
            line: Some(proc.line),
        }],
    }
}

/// The declaration of `object` in the file at `path`, or the root when the
/// file does not declare it. A file can hold several objects, and a search
/// by procedure name over the whole tree found the first object's.
pub(super) fn object_scope<'t>(
    workspace: &Workspace,
    path: &std::path::Path,
    tree: &'t tree_sitter::Tree,
    object: &str,
) -> tree_sitter::Node<'t> {
    let root = tree.root_node();
    let Some(range) = workspace
        .file_index
        .object_infos
        .get(path)
        .and_then(|infos| {
            infos
                .iter()
                .find(|info| info.name.is_identifier(object))
                .map(|info| info.range)
        })
    else {
        return root;
    };
    let Some(mut node) = root.descendant_for_byte_range(range.start_byte, range.end_byte) else {
        return root;
    };
    while node.kind() != "object_declaration" {
        match node.parent() {
            Some(parent) => node = parent,
            None => return root,
        }
    }
    node
}

fn build_procedure_catalog(workspace: &Workspace) -> ProcedureCatalog {
    let mut catalog = HashMap::new();
    let objects: Vec<(PathBuf, String)> = workspace
        .file_index
        .object_infos
        .iter()
        .flat_map(|entry| {
            let path = entry.key().clone();
            entry
                .value()
                .iter()
                .map(|info| (path.clone(), info.name.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    for (path, object_name) in objects {
        let object = object_name.identifier_key();
        let Some((text, tree)) = workspace.file_index.get_cached_parse(&path) else {
            continue;
        };
        let bytes = text.as_bytes();
        let scope = object_scope(workspace, &path, &tree, &object_name);
        let single_instance_state =
            has_object_global_declarations(scope) && declares_single_instance(scope, bytes);
        let mut stack = vec![scope];
        while let Some(node) = stack.pop() {
            if matches!(
                node.kind(),
                "procedure_declaration" | "trigger_declaration" | "event_declaration"
            ) {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(bytes).ok())
                {
                    let clean = name.unquote_identifier().into_owned();
                    catalog.insert(
                        (object.clone(), clean.identifier_key()),
                        ProcedureLocation {
                            file: path.clone(),
                            object: object_name.clone(),
                            name: clean,
                            single_instance_state,
                        },
                    );
                }
                continue;
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
    }
    ProcedureCatalog {
        procedures: catalog,
        relations: al_runtime::interpreter::records::RelationIndex::build(&*workspace.file_index),
    }
}

fn classify_reachable(
    workspace: &Workspace,
    (graph, insight): (&CallGraph, &al_insight::graph::InsightGraph),
    catalog: &ProcedureCatalog,
    root: NodeId,
    handler_support: LocalHandlerSupport,
) -> (RoutingDecision, Vec<RoutingReason>) {
    let mut decision = RoutingDecision::Interp;
    let mut reasons = Vec::new();
    let mut visited = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);
    let root_object = graph
        .node_info(root)
        .map(|info| info.object.identifier_key());
    // Workspace tables with triggers or procedures that reachable code uses:
    // their code runs locally (Validate, Insert(true), Rec.Proc()), so every
    // declaration is classified and its callees followed.
    let mut tables: Vec<String> = Vec::new();
    let mut classified_tables: HashSet<String> = HashSet::new();
    let mut walked_objects: HashSet<String> = HashSet::new();
    loop {
        while let Some(table) = tables.pop() {
            if !classified_tables.insert(table.identifier_key()) {
                continue;
            }
            classify_table_code(
                workspace,
                catalog,
                &table,
                (&mut decision, &mut reasons),
                handler_support,
                &mut tables,
                |name| {
                    let key = NodeKey::Procedure(
                        ObjectKind::Table,
                        table.identifier_key(),
                        name.identifier_key(),
                    );
                    if let Some(id) = CallGraph::node_id_for(insight, &key) {
                        if visited.insert(id) {
                            queue.push_back(id);
                        }
                    }
                },
            );
        }
        let Some(node) = queue.pop_front() else {
            break;
        };
        let Some(info) = graph.node_info(node) else {
            decision = RoutingDecision::LiveBc;
            push_reason(
                &mut reasons,
                RoutingReason {
                    message: format!(
                        "reachable call-graph node {} has no metadata; routing conservatively",
                        node.0
                    ),
                    file: None,
                    line: None,
                },
            );
            continue;
        };
        let key = (info.object.identifier_key(), info.name.identifier_key());
        if let Some(location) = catalog.get(&key) {
            if location.single_instance_state
                && !root_object
                    .as_deref()
                    .is_some_and(|root| root.is_identifier(&location.object))
            {
                decision = RoutingDecision::LiveBc;
                push_reason(
                    &mut reasons,
                    RoutingReason {
                        message: format!(
                            "reachable helper codeunit '{}' is SingleInstance: its state lasts across tests on BC, while the local runner starts each test afresh",
                            location.object
                        ),
                        file: Some(location.file.to_string_lossy().into_owned()),
                        line: None,
                    },
                );
            }
            if walked_objects.insert(key.0.clone()) {
                classify_object_globals(
                    workspace,
                    location,
                    (&mut decision, &mut reasons),
                    node != root,
                    &mut tables,
                );
            }
            classify_procedure_ast(
                workspace,
                catalog,
                location,
                &mut decision,
                &mut reasons,
                node != root,
                handler_support,
                &mut tables,
            );
        } else if !matches!(info.node_type.as_str(), "event" | "object")
            && !al_runtime::stubs::is_supported(&info.object, &info.name)
        {
            decision = RoutingDecision::LiveBc;
            push_reason(
                &mut reasons,
                RoutingReason {
                    message: format!(
                        "reachable dependency procedure '{}::{}' has no executable workspace body or native stub",
                        info.object, info.name
                    ),
                    file: None,
                    line: None,
                },
            );
        }
        for edge in graph
            .callees_of(node)
            .iter()
            .filter(|edge| edge.kind != EdgeKind::EventSubscription)
        {
            if visited.insert(edge.to) {
                queue.push_back(edge.to);
            }
        }
    }
    (decision, reasons)
}

/// Classify every trigger and procedure of workspace table `table` as
/// reachable code, reporting each declaration's name to `enqueue` so its
/// call-graph node's callees are followed.
fn classify_table_code(
    workspace: &Workspace,
    catalog: &ProcedureCatalog,
    table: &str,
    (decision, reasons): (&mut RoutingDecision, &mut Vec<RoutingReason>),
    handler_support: LocalHandlerSupport,
    tables: &mut Vec<String>,
    mut enqueue: impl FnMut(&str),
) {
    let Some(path) = workspace.file_index.object_path_of_kind(table, &["table"]) else {
        return;
    };
    let Some((text, tree)) = workspace.file_index.get_cached_parse(&path) else {
        return;
    };
    let scope = object_scope(workspace, &path, &tree, table);
    let location = ProcedureLocation {
        file: path.clone(),
        object: table.to_string(),
        name: String::new(),
        single_instance_state: false,
    };
    for declaration in ast::table_code_declarations(scope) {
        ast::classify_declaration(
            workspace,
            catalog,
            &location,
            (&tree, &text, declaration),
            (&mut *decision, &mut *reasons),
            true,
            handler_support,
            tables,
        );
        if let Some(name) = declaration
            .child_by_field_name("name")
            .and_then(|name| name.utf8_text(text.as_bytes()).ok())
        {
            enqueue(&name.unquote_identifier());
        }
    }
}

fn local_handler_support(
    workspace: &Workspace,
    codeunit: &TestCodeunit,
    procedure: &al_analysis::queries::tests::TestProcedure,
) -> (LocalHandlerSupport, Vec<RoutingReason>) {
    let mut support = LocalHandlerSupport::default();
    let mut reasons = Vec::new();
    if procedure.handler_functions.is_empty() {
        return (support, reasons);
    }

    let path = std::path::Path::new(&codeunit.file);
    let Some((text, tree)) = workspace.file_index.get_cached_parse(path) else {
        reasons.push(RoutingReason {
            message:
                "cannot inspect configured test handlers because the codeunit parse is unavailable"
                    .to_string(),
            file: Some(codeunit.file.clone()),
            line: Some(procedure.line),
        });
        return (support, reasons);
    };
    let source = text.as_bytes();
    for handler_name in &procedure.handler_functions {
        let scope = object_scope(workspace, path, &tree, &codeunit.name);
        let Some(handler) = find_callable_node(scope, source, handler_name) else {
            reasons.push(RoutingReason {
                message: format!(
                    "configured handler procedure '{handler_name}' is missing from the test codeunit"
                ),
                file: Some(codeunit.file.clone()),
                line: Some(procedure.line),
            });
            continue;
        };
        let matches = [
            (
                "MessageHandler",
                callable_has_attribute(handler, source, "MessageHandler"),
            ),
            (
                "ConfirmHandler",
                callable_has_attribute(handler, source, "ConfirmHandler"),
            ),
            (
                "StrMenuHandler",
                callable_has_attribute(handler, source, "StrMenuHandler"),
            ),
            (
                "HyperlinkHandler",
                callable_has_attribute(handler, source, "HyperlinkHandler"),
            ),
        ];
        let matched: Vec<_> = matches
            .into_iter()
            .filter_map(|(kind, present)| present.then_some(kind))
            .collect();
        let [kind] = matched.as_slice() else {
            reasons.push(RoutingReason {
                message: format!(
                    "configured handler '{handler_name}' must declare exactly one supported local handler attribute; found {}",
                    matched.len()
                ),
                file: Some(codeunit.file.clone()),
                line: Some(handler.start_position().row as u32 + 1),
            });
            continue;
        };
        let slot = match *kind {
            "MessageHandler" => &mut support.message,
            "ConfirmHandler" => &mut support.confirm,
            "StrMenuHandler" => &mut support.str_menu,
            "HyperlinkHandler" => &mut support.hyperlink,
            _ => unreachable!("matched from the fixed supported handler set"),
        };
        if *slot {
            reasons.push(RoutingReason {
                message: format!(
                    "test configures more than one {kind}; the local runtime cannot choose one deterministically"
                ),
                file: Some(codeunit.file.clone()),
                line: Some(handler.start_position().row as u32 + 1),
            });
        } else {
            *slot = true;
        }
    }
    (support, reasons)
}

fn callable_has_attribute(callable: tree_sitter::Node<'_>, source: &[u8], wanted: &str) -> bool {
    let matches = |attribute: tree_sitter::Node<'_>| {
        attribute.utf8_text(source).ok().is_some_and(|text| {
            text.trim()
                .trim_start_matches('[')
                .split(['(', ';', ']'])
                .next()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(wanted))
        })
    };
    let mut cursor = callable.walk();
    if callable
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), "attribute" | "attribute_list") && matches(child))
    {
        return true;
    }
    let mut sibling = callable.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute" | "attribute_list" if matches(node) => return true,
            "attribute" | "attribute_list" | "comment" => {}
            _ => break,
        }
        sibling = node.prev_sibling();
    }
    false
}

/// `SingleInstance = true;` on the object.
fn declares_single_instance(object: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let Some(body) = object.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    let single = body.named_children(&mut cursor).any(|child| {
        child.kind() == "property_assignment"
            && child
                .utf8_text(source)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .split_whitespace()
                .collect::<String>()
                .starts_with("singleinstance=true")
    });
    single
}

/// Whether the object declares a global variable. Labels are constants and
/// do not count.
fn has_object_global_declarations(root: tree_sitter::Node<'_>) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "object_var_section" {
            let mut cursor = node.walk();
            return node
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "object_variable_declaration")
                .any(|declaration| {
                    let mut declaration_cursor = declaration.walk();
                    let mut children = declaration.named_children(&mut declaration_cursor);
                    children.any(|child| child.kind() == "regular_variable_declaration")
                });
        }
        if matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_declaration"
        ) {
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// Classify the record variables in an object's own `var` section. Those
/// globals are visible to every procedure of the object, including tests that
/// never name them, so the caller walks each reached object once.
fn classify_object_globals(
    workspace: &Workspace,
    location: &ProcedureLocation,
    (decision, reasons): (&mut RoutingDecision, &mut Vec<RoutingReason>),
    reachable: bool,
    tables: &mut Vec<String>,
) {
    let Some((text, tree)) = workspace.file_index.get_cached_parse(&location.file) else {
        return;
    };
    let bytes = text.as_bytes();
    let mut stack = vec![object_scope(
        workspace,
        &location.file,
        &tree,
        &location.object,
    )];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_declaration"
        ) {
            continue;
        }
        if node.kind() == "object_var_section" {
            let mut declarations = node.walk();
            for declaration in node.named_children(&mut declarations) {
                if declaration.kind() != "object_variable_declaration" {
                    continue;
                }
                let mut variables = declaration.walk();
                for variable in declaration.named_children(&mut variables) {
                    if variable.kind() != "regular_variable_declaration" {
                        continue;
                    }
                    let Some(type_node) = variable.child_by_field_name("type") else {
                        continue;
                    };
                    classify_type_reference(
                        workspace,
                        type_node,
                        bytes,
                        &location.file,
                        (&mut *decision, &mut *reasons),
                        reachable,
                        tables,
                    );
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
}

mod ast;
mod chain;
#[cfg(test)]
mod tests;

use ast::*;

#[cfg(test)]
fn classify_body(body: &str) -> (RoutingDecision, Vec<RoutingReason>) {
    let wrapped = format!("codeunit 50100 X {{ {body} }}");
    let parsed = al_syntax::AlParser::parse_quick(&wrapped);
    let bytes = wrapped.as_bytes();
    let mut decision = RoutingDecision::Interp;
    let mut reasons = Vec::new();
    let mut stack = vec![parsed.tree.root_node()];
    while let Some(node) = stack.pop() {
        if let Some(type_node) = (node.kind() == "regular_variable_declaration")
            .then(|| node.child_by_field_name("type"))
            .flatten()
        {
            let ty = type_node.utf8_text(bytes).unwrap_or("");
            if PLATFORM_TYPES.iter().any(|candidate| {
                ty.split_whitespace()
                    .next()
                    .is_some_and(|part| part.eq_ignore_ascii_case(candidate))
            }) {
                decision = RoutingDecision::LiveBc;
            }
        }
        if node.kind() == "postfix_expression" {
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            if children.len() == 1 {
                let name = children[0].utf8_text(bytes).unwrap_or("").trim();
                if PLATFORM_GLOBALS
                    .iter()
                    .any(|candidate| name.eq_ignore_ascii_case(candidate))
                {
                    decision = RoutingDecision::LiveBc;
                    reasons.push(RoutingReason {
                        message: format!("calls {name}"),
                        file: None,
                        line: None,
                    });
                }
            }
            if let Some(last) = children.last() {
                let method = match last.kind() {
                    "member_call_suffix" | "scope_call_suffix" => last
                        .child_by_field_name("member")
                        .and_then(|member| member.utf8_text(bytes).ok()),
                    "call_suffix" => children.first().and_then(|name| name.utf8_text(bytes).ok()),
                    _ => None,
                };
                if let Some(method) = method.map(str::trim) {
                    if al_runtime::interpreter::records::supports_record_method(method) {
                        decision = decision.max(RoutingDecision::InterpRecord);
                        reasons.push(RoutingReason {
                            message: format!("calls {method}"),
                            file: None,
                            line: None,
                        });
                    }
                    if PLATFORM_GLOBALS
                        .iter()
                        .any(|candidate| method.eq_ignore_ascii_case(candidate))
                        || matches!(method.to_ascii_lowercase().as_str(), "run" | "runmodal")
                    {
                        decision = RoutingDecision::LiveBc;
                        reasons.push(RoutingReason {
                            message: format!("calls {method}"),
                            file: None,
                            line: None,
                        });
                    }
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    (decision, reasons)
}

#[cfg(test)]
fn record_subtypes(body: &str) -> Vec<String> {
    let wrapped = format!("codeunit 50100 X {{ {body} }}");
    let parsed = al_syntax::AlParser::parse_quick(&wrapped);
    let bytes = wrapped.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![parsed.tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "regular_variable_declaration" {
            if let Some(text) = node
                .child_by_field_name("type")
                .and_then(|ty| ty.utf8_text(bytes).ok())
                .filter(|ty| {
                    ty.split_whitespace()
                        .next()
                        .is_some_and(|part| part.eq_ignore_ascii_case("record"))
                })
            {
                let subtype = text["record".len()..].unquote_identifier().into_owned();
                if !subtype.is_empty()
                    && !out.iter().any(|seen: &String| seen.is_identifier(&subtype))
                {
                    out.push(subtype);
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    out.sort_by_key(|name| name.identifier_key());
    out
}

/// `RoutingDecision::max` — pick the more conservative (capability-rich)
/// option. Implemented manually so we don't need to derive `Ord`.
impl RoutingDecision {
    fn max(self, other: RoutingDecision) -> RoutingDecision {
        fn rank(d: RoutingDecision) -> u8 {
            match d {
                RoutingDecision::Interp => 0,
                RoutingDecision::InterpRecord => 1,
                RoutingDecision::LiveBc => 2,
            }
        }
        if rank(self) >= rank(other) {
            self
        } else {
            other
        }
    }
}

/// End-to-end through the test-engine entry point: changing a helper's file
/// must select the test that calls it via call-graph reachability, and report
/// `CallGraph` mode. (Exhaustive cases live in `al_analysis::queries::tests`.)
#[cfg(test)]
mod affected_smoke {
    use super::{affected_tests_detailed, AffectedMode};
    use al_workspace::Workspace;
    use std::path::PathBuf;

    #[test]
    fn affected_selection_uses_call_graph_reachability() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/ws/helper.al"),
            "codeunit 50100 Helper\n{\n    procedure DoWork()\n    begin\n    end;\n}\n"
                .to_string(),
        );
        ws.file_index.add_file(
            PathBuf::from("/ws/tests.al"),
            concat!(
                "codeunit 50101 MyTests\n{\n    Subtype = Test;\n\n",
                "    [Test]\n    procedure TestCallsHelper()\n",
                "    var\n        H: Codeunit Helper;\n",
                "    begin\n        H.DoWork();\n    end;\n}\n"
            )
            .to_string(),
        );

        let changed = vec!["/ws/helper.al".to_string()];
        let result = affected_tests_detailed(&ws, &changed).unwrap();

        assert_eq!(result.mode, AffectedMode::CallGraph);
        assert_eq!(result.tests.len(), 1, "got {:?}", result.tests);
        assert_eq!(result.tests[0].method_name, "TestCallsHelper");
    }
}
