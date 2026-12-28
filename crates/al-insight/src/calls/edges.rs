//! Resolving call sites to call-graph edges.

use super::*;
use al_syntax::binding::{CallTarget, ImplicitCall, ObjectNames, RecordScope};
use al_syntax::IdentifierText;

/// Populate call graph edges for a single procedure.
///
/// Extracts call sites from the procedure body, then:
/// - `BareCall` → checks the page's implicit record before the object.
/// - `MemberCall` → resolves object against `symbols`, then finds method in `insight`.
/// - `RecordOp` (any `RunTrigger`) → resolves variable to table via `var_types`,
///   then finds the table's `OnBefore{Op}Event` / `OnAfter{Op}Event` in `insight`.
///   In table code `Rec`, `xRec` and a bare record method (`Modify()`) are
///   records of the table itself.
// Tree-walk inputs (tree / source / current object) plus three lookup tables
// (symbols / insight graph / call graph) plus variable-type map plus the
// procedure node ID. All independent. A bundling struct doesn't shrink the
// call sites; it just splits the type's lifetime in two.
#[allow(clippy::too_many_arguments)]
pub fn populate_call_edges_for_procedure(
    tree: &tree_sitter::Tree,
    source: &str,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    populate_declarations(
        tree.root_node(),
        Some(tree),
        source,
        object_kind,
        object_name,
        procedure_name,
        symbols,
        insight,
        call_graph,
    );
}

/// [`populate_call_edges_for_procedure`] for the procedures declared inside
/// `object_node` under that name. In a file holding several objects, two of
/// them can declare the same procedure name (an interface and its
/// implementation). A whole-tree lookup found the first.
// The same inputs as `populate_call_edges_for_procedure` plus the object node,
// for the same reason.
#[allow(clippy::too_many_arguments)]
pub fn populate_call_edges_in_object(
    object_node: tree_sitter::Node<'_>,
    source: &str,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    populate_declarations(
        object_node,
        None,
        source,
        object_kind,
        object_name,
        procedure_name,
        symbols,
        insight,
        call_graph,
    );
}

#[allow(clippy::too_many_arguments)]
fn populate_declarations<'a>(
    object_node: tree_sitter::Node<'a>,
    tree: Option<&'a tree_sitter::Tree>,
    source: &'a str,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    let key = procedure_name.identifier_key();
    for node in find_procedures_in_node(object_node, source.as_bytes(), &key) {
        let Some(object) = enclosing_object(node) else {
            continue;
        };
        let scope = match tree {
            Some(tree) => ObjectScope::from_tree(object, tree, source, None),
            None => ObjectScope::new(object, source),
        };
        populate_call_edges_from_nodes(
            &[node],
            &scope,
            object_kind,
            object_name,
            procedure_name,
            symbols,
            insight,
            call_graph,
        );
    }
}

/// Every procedure and trigger declared under `object_node`, keyed by
/// lowercase name, each list in document order. One walk of the object
/// serves every name, where [`find_procedures_in_node`] walks it per name.
pub(super) fn procedures_by_name<'a>(
    object_node: tree_sitter::Node<'a>,
    source: &[u8],
) -> HashMap<String, Vec<tree_sitter::Node<'a>>> {
    let mut found: HashMap<String, Vec<tree_sitter::Node<'a>>> = HashMap::new();
    let mut stack = vec![object_node];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
            {
                found
                    .entry(name.unquote_identifier().identifier_key())
                    .or_default()
                    .push(node);
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    for nodes in found.values_mut() {
        nodes.sort_by_key(|node| node.start_byte());
    }
    found
}

/// [`populate_call_edges_in_object`] for declarations already found in the
/// object of `scope`.
#[allow(clippy::too_many_arguments)]
pub(super) fn populate_call_edges_from_nodes<'a>(
    proc_nodes: &[tree_sitter::Node<'a>],
    scope: &ObjectScope<'a>,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    // Every declaration of the name adds its edges to the one node: each
    // field's `OnValidate`, each overload.
    for proc_node in proc_nodes {
        let calls = ProcedureCalls::from_node(*proc_node, scope);
        resolve_procedure_calls(
            &calls,
            object_kind,
            object_name,
            procedure_name,
            symbols,
            insight,
            call_graph,
        );
    }
}

/// What resolving one procedure's outgoing edges reads from its body, kept
/// without the tree it came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcedureCalls {
    /// The calls the body makes, in the order the walk finds them.
    pub call_sites: Box<[CallSite]>,
    /// Lowercase variable or parameter name to table, for `Record` types.
    pub record_vars: SortedMap<CompactString, CompactString>,
    /// Lowercase variable or parameter name to object, for codeunit, page,
    /// report, xmlport, query and interface types.
    pub object_vars: SortedMap<CompactString, CompactString>,
    /// Lowercase variable or parameter name to the declared kind of its
    /// object, for the entries of `object_vars`. A codeunit variable
    /// `Sales` calls the codeunit `Sales`, not a page of the same name.
    #[serde(default)]
    pub object_var_kinds: SortedMap<CompactString, ObjectKind>,
    /// Receiver to the members that the body uses without an argument list,
    /// as `Total` in `Entry.Total`. One that is a procedure is a call.
    #[serde(default)]
    pub member_uses: MemberUses,
    /// The bare names that can be calls without an argument list.
    #[serde(default)]
    pub bare_uses: Box<[BareUses]>,
    /// Sorted indices into `call_sites` where a bare call can use the page record.
    #[serde(default)]
    pub implicit_calls: Box<[usize]>,
}

/// Bare names without an argument list that share the records which come
/// before the object. See [`al_syntax::binding`] for the order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BareUses {
    pub records: Box<[RecordScope]>,
    /// Each name, and whether the object declares a procedure it can call.
    pub names: Box<[(CompactString, bool)]>,
}

/// Receiver to the members used without an argument list.
type MemberUses = SortedMap<CompactString, Box<[CompactString]>>;

/// [`BareUses`] while its names are collected.
type BareGroup = (Vec<RecordScope>, Vec<(CompactString, bool)>);

/// Groups `calls` by receiver and by records. A name that a body uses many
/// times is kept once.
fn implicit_uses(calls: Vec<ImplicitCall<'_>>, source: &str) -> (MemberUses, Box<[BareUses]>) {
    let mut members: std::collections::BTreeMap<CompactString, Vec<CompactString>> =
        std::collections::BTreeMap::new();
    let mut bare: Vec<BareGroup> = Vec::new();
    for call in calls {
        let name = CompactString::from(call.name.identifier_key());
        match call.target {
            CallTarget::Member(None) => {}
            CallTarget::Member(Some(receiver)) => {
                let Some(receiver) = al_syntax::node_text_clean(receiver, source.as_bytes()) else {
                    continue;
                };
                let names = members.entry(receiver.identifier_key().into()).or_default();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            CallTarget::Bare { records, own } => {
                let group = match bare.iter().position(|(group, _)| *group == records) {
                    Some(group) => group,
                    None => {
                        bare.push((records, Vec::new()));
                        bare.len() - 1
                    }
                };
                let names = &mut bare[group].1;
                if !names.contains(&(name.clone(), own)) {
                    names.push((name, own));
                }
            }
        }
    }
    (
        members
            .into_iter()
            .map(|(receiver, names)| (receiver, names.into_boxed_slice()))
            .collect(),
        bare.into_iter()
            .map(|(records, names)| BareUses {
                records: records.into_boxed_slice(),
                names: names.into_boxed_slice(),
            })
            .collect(),
    )
}

/// What every procedure of one object reads from the object. Read it once for
/// the object: it visits all the declarations of the object.
pub struct ObjectScope<'a> {
    object: tree_sitter::Node<'a>,
    source: &'a str,
    names: ObjectNames<'a>,
    implicit_page: bool,
    record_vars: HashMap<String, String>,
    object_vars: HashMap<String, String>,
    object_var_kinds: std::collections::BTreeMap<String, ObjectKind>,
}

impl<'a> ObjectScope<'a> {
    pub fn new(object: tree_sitter::Node<'a>, source: &'a str) -> Self {
        let (record_vars, object_vars) = object_global_var_types(object, source);
        let mut object_var_kinds = std::collections::BTreeMap::new();
        if let Some(body) = object.child_by_field_name("body") {
            declared_object_kinds(body, source.as_bytes(), &mut object_var_kinds);
        }
        Self {
            object,
            source,
            names: ObjectNames::new(object, source),
            implicit_page: false,
            record_vars,
            object_vars,
            object_var_kinds,
        }
    }

    pub(super) fn from_tree(
        object: tree_sitter::Node<'a>,
        tree: &'a tree_sitter::Tree,
        source: &'a str,
        file: Option<(&FileIndex, &Path)>,
    ) -> Self {
        Self::with_settings(
            object,
            tree,
            source,
            || {
                file.map(|(index, path)| index.preprocessor_symbols_for(path))
                    .unwrap_or_default()
            },
            || !file.is_some_and(|(index, path)| index.no_implicit_with_for(path)),
        )
    }

    pub(super) fn with_settings(
        object: tree_sitter::Node<'a>,
        tree: &'a tree_sitter::Tree,
        source: &'a str,
        symbols: impl FnOnce() -> Arc<[String]>,
        default: impl FnOnce() -> bool,
    ) -> Self {
        let mut scope = Self::new(object, source);
        if matches!(
            object.child_by_field_name("kind").map(|kind| kind.kind()),
            Some("kw_page" | "kw_pageextension")
        ) {
            let resolver = al_syntax::TypeResolver::new(tree, source);
            scope.implicit_page = resolver
                .implicit_with_override(object, symbols)
                .unwrap_or_else(default);
        }
        scope
    }
}

impl ProcedureCalls {
    /// The calls outside the procedures of one object: in its section heads
    /// and in properties that take an expression, such as `CaptionClass`.
    pub fn from_object_heads(scope: &ObjectScope<'_>) -> Self {
        Self::new(
            section_sites(scope.object, scope.source, scope.implicit_page),
            scope.names.in_heads(),
            scope.record_vars.clone(),
            scope.object_vars.clone(),
            scope.object_var_kinds.clone(),
            scope.source,
        )
    }

    /// Read the calls and variable types of one declaration node in the
    /// object of `scope`.
    pub fn from_node<'a>(proc_node: tree_sitter::Node<'a>, scope: &ObjectScope<'a>) -> Self {
        let source = scope.source;
        // Variables of the object are visible in every procedure. The
        // procedure's own variables and parameters win on a clash.
        let mut record_vars = scope.record_vars.clone();
        let mut object_vars = scope.object_vars.clone();
        let mut object_var_kinds = scope.object_var_kinds.clone();
        declared_object_kinds(proc_node, source.as_bytes(), &mut object_var_kinds);
        record_vars.extend(procedure_var_types_in_node(proc_node, source));
        // Object-typed variables (codeunit / page / report / xmlport /
        // query / interface), not just Record. Used to resolve
        // `MyVar.Method()` where `MyVar` is e.g. `Codeunit "Sales-Post"`:
        // looking up `MyVar` itself in the symbol index matched only when
        // the variable name happened to equal a real object name.
        object_vars.extend(procedure_object_var_types_in_node(proc_node, source));
        Self::new(
            declaration_sites(proc_node, source, scope.implicit_page),
            scope.names.in_declaration(proc_node),
            record_vars,
            object_vars,
            object_var_kinds,
            source,
        )
    }

    fn new(
        (call_sites, implicit_calls): (Vec<CallSite>, Vec<usize>),
        implicit: Vec<ImplicitCall<'_>>,
        record_vars: HashMap<String, String>,
        object_vars: HashMap<String, String>,
        object_var_kinds: std::collections::BTreeMap<String, ObjectKind>,
        source: &str,
    ) -> Self {
        let (member_uses, bare_uses) = implicit_uses(implicit, source);
        Self {
            call_sites: call_sites.into_boxed_slice(),
            record_vars: record_vars
                .into_iter()
                .map(|(name, ty)| (name.into(), ty.into()))
                .collect(),
            object_vars: object_vars
                .into_iter()
                .map(|(name, ty)| (name.into(), ty.into()))
                .collect(),
            object_var_kinds: object_var_kinds
                .into_iter()
                .map(|(name, kind)| (name.into(), kind))
                .collect(),
            member_uses,
            bare_uses,
            implicit_calls: implicit_calls.into_boxed_slice(),
        }
    }
}

/// Add the declared object kind of each variable and parameter declared
/// directly in `container` (an object body or a procedure) to `kinds`,
/// keyed by lowercase name. A later declaration of a name replaces an
/// earlier one, so a procedure's own variables win over the object's.
///
/// `object_global_var_types` and `procedure_object_var_types_in_node` in
/// var_types.rs return the object name only, so this reads the type
/// keyword of the same declarations with `parse_type_reference_for_record`.
fn declared_object_kinds(
    container: tree_sitter::Node<'_>,
    source: &[u8],
    kinds: &mut std::collections::BTreeMap<String, ObjectKind>,
) {
    let mut cursor = container.walk();
    for child in container.children(&mut cursor) {
        match child.kind() {
            "var_section"
            | "variable_declaration"
            | "parameter_list"
            | "object_var_section"
            | "object_variable_declaration" => declared_object_kinds(child, source, kinds),
            "regular_variable_declaration" | "parameter" => {
                let (Some(name), Some(type_node)) = (
                    child.child_by_field_name("name"),
                    child.child_by_field_name("type"),
                ) else {
                    continue;
                };
                let Ok(name) = name.utf8_text(source) else {
                    continue;
                };
                let (keyword, _) = parse_type_reference_for_record(type_node, source);
                if let Ok(kind) = keyword.parse::<ObjectKind>() {
                    kinds.insert(name.unquote_identifier().identifier_key(), kind);
                }
            }
            _ => {}
        }
    }
}

/// Add the edges `calls` gives the callable member `procedure_name` of the
/// object `object_name`.
///
/// The tree path ([`populate_call_edges_in_object`]) and the summary path
/// both resolve through this function, so a graph built from summaries has
/// the edges a graph built from trees has.
#[allow(clippy::too_many_arguments)]
pub fn resolve_procedure_calls(
    calls: &ProcedureCalls,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    // A callable workspace member can be represented by three graph node
    // variants. Event publishers and subscribers used to be registered as
    // `Event` / `Subscriber`, but this resolver looked only for `Procedure`.
    // Their bodies consequently had no outgoing edges: calls made by an event
    // subscriber disappeared from every transitive analysis. Resolve the
    // actual callable node so transaction lint, affected tests, coverage, and
    // event tracing all see the complete stack.
    let caller_id = match callable_node_id(insight, object_kind, object_name, procedure_name) {
        Some(id) => id,
        None => return,
    };
    resolve_calls_from(
        caller_id,
        calls,
        object_kind,
        object_name,
        symbols,
        insight,
        call_graph,
    );
}

/// Add the edges for the calls in the section heads of an object, such as a
/// page `field(...; Expr)` or a report `column(...; Expr)`. No procedure
/// contains these expressions, so the object node is the caller.
pub fn resolve_object_head_calls(
    calls: &ProcedureCalls,
    object_kind: ObjectKind,
    object_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    if calls.call_sites.is_empty() && calls.member_uses.is_empty() && calls.bare_uses.is_empty() {
        return;
    }
    let key = NodeKey::Object(object_kind, object_name.identifier_key());
    let Some(caller_id) = CallGraph::node_id_for(insight, &key) else {
        return;
    };
    resolve_calls_from(
        caller_id,
        calls,
        object_kind,
        object_name,
        symbols,
        insight,
        call_graph,
    );
}

fn resolve_calls_from(
    caller_id: NodeId,
    calls: &ProcedureCalls,
    object_kind: ObjectKind,
    object_name: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    let var_types = &calls.record_vars;
    // Table and table extension code runs on a record of the table, page
    // and page extension code on a record of the source table.
    let own_table = self_targets("Rec", object_kind, object_name, symbols)
        .and_then(|targets| targets.into_iter().next())
        .map(|(_, table)| table);
    let own_table = own_table.as_deref();
    let mut receivers = Receivers {
        calls,
        object_kind,
        object_name,
        symbols,
        found: HashMap::new(),
    };

    for (index, site) in calls.call_sites.iter().enumerate() {
        match site {
            CallSite::BareCall { name } => {
                // An argument list still calls the record method when a
                // parameter has that name. Only a missing method falls
                // through to a procedure or publisher on the page.
                if own_table.is_some()
                    && calls.implicit_calls.binary_search(&index).is_ok()
                    && !al_syntax::language_data::is_record_method(name)
                    && !al_syntax::language_data::is_builtin_function(name)
                {
                    let targets = receivers.targets("Rec");
                    if let Some(target) =
                        unique_record_method(object_kind, object_name, &targets, name, symbols)
                    {
                        if link_member(
                            caller_id,
                            std::slice::from_ref(target),
                            name,
                            symbols,
                            insight,
                            call_graph,
                        ) {
                            continue;
                        }
                    }
                }
                let name_lower = name.as_str().identifier_key();
                let obj_lower = object_name.identifier_key();
                let callee_key =
                    NodeKey::Procedure(object_kind, obj_lower.clone(), name_lower.clone());
                if let Some(callee_id) = CallGraph::node_id_for(insight, &callee_key) {
                    call_graph.add_direct_call(caller_id, callee_id);
                } else {
                    // Also check if the call target is an event publisher on the same object
                    // (e.g. DoProcess() calling OnBeforeProcess() which is an IntegrationEvent)
                    let event_key = NodeKey::Event(object_kind, obj_lower, name_lower);
                    if let Some(event_id) = CallGraph::node_id_for(insight, &event_key) {
                        call_graph.add_direct_call(caller_id, event_id);
                        // Firing the event also runs every subscriber.
                        link_event_subscribers(caller_id, event_id, call_graph);
                    } else if let Some((table, op)) =
                        own_table.zip(RecordOp::from_method_name(name))
                    {
                        link_record_op_events(caller_id, table, op, insight, call_graph);
                    }
                }
            }
            CallSite::MemberCall { object, method } => {
                let targets = receivers.targets(object);
                link_member(caller_id, &targets, method, symbols, insight, call_graph);
            }
            // The table's OnBefore/OnAfter{Op}Event are raised whatever
            // `RunTrigger` is: it decides only whether the table's own
            // OnInsert/OnModify/OnDelete code runs, which is why subscribers
            // test `if not RunTrigger then exit`. `Cust.Modify()` reaches
            // them as surely as `Cust.Modify(true)`.
            CallSite::RecordOp {
                variable,
                op,
                run_trigger,
            } => {
                let table_name = match var_types.get(&variable.identifier_key()) {
                    Some(table) => table.as_str(),
                    None => match own_table {
                        Some(table)
                            if variable.eq_ignore_ascii_case("Rec")
                                || variable.eq_ignore_ascii_case("xRec") =>
                        {
                            table
                        }
                        _ => continue,
                    },
                };
                link_record_op_events(caller_id, table_name, *op, insight, call_graph);
                if *run_trigger {
                    link_record_trigger(caller_id, table_name, *op, insight, call_graph);
                }
            }
            CallSite::CodeunitRun { target } => {
                // `Codeunit.Run(Codeunit::"X")` dispatches to X.OnRun.
                let onrun_key = NodeKey::Procedure(
                    ObjectKind::Codeunit,
                    target.as_str().identifier_key(),
                    "onrun".to_string(),
                );
                if let Some(onrun_id) = CallGraph::node_id_for(insight, &onrun_key) {
                    call_graph.add_indirect_call(caller_id, onrun_id);
                }
            }
        }
    }

    for (receiver, members) in calls.member_uses.iter() {
        let table = || {
            var_types
                .get(receiver)
                .map(CompactString::as_str)
                .or(own_table.filter(|_| matches!(receiver.as_str(), "rec" | "xrec")))
        };
        for member in members {
            if insight.has_member_named(member) {
                let targets = receivers.targets(receiver);
                if link_member(caller_id, &targets, member, symbols, insight, call_graph) {
                    continue;
                }
            }
            // `Entry.Modify;` raises the table events, and does not run the
            // trigger of the table.
            if let Some((op, table)) = RecordOp::from_method_name(member).zip(table()) {
                link_record_op_events(caller_id, table, op, insight, call_graph);
            }
        }
    }
    for uses in &calls.bare_uses {
        let mut names = uses
            .names
            .iter()
            .filter(|(name, _)| {
                insight.has_member_named(name) || RecordOp::from_method_name(name).is_some()
            })
            .peekable();
        if names.peek().is_none() {
            continue;
        }
        let own = [(object_kind, object_name.to_string())];
        let records: Vec<_> = uses
            .records
            .iter()
            .map(|record| (record, receivers.record(record)))
            .collect();
        for (name, is_own) in names {
            let mut link = |targets: &[(ObjectKind, String)]| {
                link_member(caller_id, targets, name, symbols, insight, call_graph)
            };
            // A `with` record that has the name decides the meaning. The
            // `NoImplicitWith` feature of the app turns the implicit record
            // off, so the object is linked as well as that record.
            let hidden = records.iter().any(|(record, targets)| match record {
                RecordScope::With(_) => link(targets) || has_field(targets, name, symbols),
                RecordScope::Table(_) | RecordScope::SourceTableOf(_) => {
                    link(targets);
                    false
                }
                RecordScope::Base(_) => false,
            });
            if hidden || (*is_own && link(&own)) {
                continue;
            }
            for (record, targets) in &records {
                if matches!(record, RecordScope::Base(_)) {
                    link(targets);
                }
            }
            // `Modify;` works on the nearest record.
            let Some(op) = RecordOp::from_method_name(name) else {
                continue;
            };
            let nearest = match records.first() {
                Some((_, targets)) => targets.clone(),
                None => receivers.targets("Rec"),
            };
            if let Some((ObjectKind::Table, table)) = nearest.first() {
                if !has_field(&nearest, name, symbols) {
                    link_record_op_events(caller_id, table, op, insight, call_graph);
                }
            }
        }
    }
}

type Targets = std::rc::Rc<[(ObjectKind, String)]>;

/// The objects whose procedures a receiver reaches, looked up once for each
/// receiver of a body.
struct Receivers<'a> {
    calls: &'a ProcedureCalls,
    object_kind: ObjectKind,
    object_name: &'a str,
    symbols: &'a SymbolIndex,
    found: HashMap<String, Targets>,
}

impl Receivers<'_> {
    /// `this` and `Rec` name no variable: they are this object, or the record
    /// the page or table extension works on and that table's extensions. A
    /// record variable is its table or one of the extensions of it. Another
    /// variable is the object of its declared type and kind. A name without a
    /// declaration is an object itself, as in `Customer.Get()`.
    fn targets(&mut self, receiver: &str) -> Targets {
        let key = receiver.identifier_key();
        if let Some(targets) = self.found.get(&key) {
            return targets.clone();
        }
        let targets: Targets =
            self_targets(receiver, self.object_kind, self.object_name, self.symbols)
                .or_else(|| {
                    let table = self.calls.record_vars.get(&key)?;
                    Some(record_targets(table, self.symbols))
                })
                .unwrap_or_else(|| {
                    let object = self.calls.object_vars.get(&key);
                    let object = object.map_or(receiver, CompactString::as_str);
                    let declared_kind = self.calls.object_var_kinds.get(&key);
                    self.symbols
                        .get_by_name(object)
                        .into_iter()
                        .filter(|entry| declared_kind.is_none_or(|kind| entry.kind == *kind))
                        .map(|entry| (entry.kind, entry.name.clone()))
                        .collect()
                })
                .into();
        self.found.insert(key, targets.clone());
        targets
    }

    fn record(&mut self, record: &RecordScope) -> Targets {
        match record {
            RecordScope::With(value) => {
                let value = value.unquote_identifier();
                self.targets(&value)
            }
            RecordScope::Table(table) => record_targets(table, self.symbols).into(),
            RecordScope::SourceTableOf(page) => self
                .symbols
                .get_by_name(page)
                .into_iter()
                .filter(|entry| entry.kind == ObjectKind::Page)
                .find_map(|entry| self.symbols.table_property(&entry, "SourceTable"))
                .map(|table| record_targets(&table, self.symbols))
                .unwrap_or_default()
                .into(),
            RecordScope::Base(base) if self.object_kind == ObjectKind::PageExtension => {
                std::rc::Rc::new([(ObjectKind::Page, base.clone())])
            }
            RecordScope::Base(base) => record_targets(base, self.symbols).into(),
        }
    }
}

/// The graph keys omit the package. Do not pick a method from one of
/// several same-named tables, or guess between competing extensions.
fn unique_record_method<'a>(
    kind: ObjectKind,
    object: &str,
    targets: &'a [(ObjectKind, String)],
    name: &str,
    symbols: &SymbolIndex,
) -> Option<&'a (ObjectKind, String)> {
    let unique = |kind, object: &str| {
        let mut entries = symbols
            .get_by_name(object)
            .into_iter()
            .filter(|entry| entry.kind == kind);
        let entry = entries.next()?;
        entries.next().is_none().then_some(entry)
    };
    let owner = unique(kind, object)?;
    if kind == ObjectKind::PageExtension {
        unique(
            ObjectKind::Page,
            &owner.extends.as_deref()?.unquote_identifier(),
        )?;
    }
    let mut found = None;
    for target in targets {
        let entry = unique(target.0, &target.1)?;
        if entry
            .methods
            .iter()
            .any(|method| !method.is_local && method.name.is_identifier(name))
        {
            if found.is_some() {
                return None;
            }
            found = Some(target);
        }
    }
    found
}

/// Whether one of the tables `targets` has a field `name`.
fn has_field(targets: &[(ObjectKind, String)], name: &str, symbols: &SymbolIndex) -> bool {
    targets.iter().any(|(kind, object)| {
        symbols
            .get_by_name(object)
            .iter()
            .filter(|entry| entry.kind == *kind)
            .any(|entry| entry.fields.iter().any(|f| f.name.is_identifier(name)))
    })
}

/// Adds the edges for a call of `method` on one of `targets`, and returns
/// whether one of them declares it.
fn link_member(
    caller_id: NodeId,
    targets: &[(ObjectKind, String)],
    method: &str,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) -> bool {
    let method = method.identifier_key();
    let mut linked = false;
    for (kind, name) in targets {
        let object = name.identifier_key();
        let callee = NodeKey::Procedure(*kind, object.clone(), method.clone());
        if let Some(callee_id) = CallGraph::node_id_for(insight, &callee) {
            call_graph.add_direct_call(caller_id, callee_id);
            linked = true;
        }
        // The member can be an event publisher. Firing it reaches the event
        // node and every subscriber.
        let event = NodeKey::Event(*kind, object, method.clone());
        if let Some(event_id) = CallGraph::node_id_for(insight, &event) {
            call_graph.add_direct_call(caller_id, event_id);
            link_event_subscribers(caller_id, event_id, call_graph);
            linked = true;
        }
        // The codeunit behind an interface is not known from the source, so
        // the method of each codeunit that implements it can run.
        if *kind == ObjectKind::Interface {
            for implementer in find_interface_implementors(symbols, name) {
                let key = NodeKey::Procedure(
                    implementer.kind,
                    implementer.name.identifier_key(),
                    method.clone(),
                );
                if let Some(id) = CallGraph::node_id_for(insight, &key) {
                    call_graph.add_indirect_call(caller_id, id);
                    linked = true;
                }
            }
        }
    }
    linked
}

/// The objects `this.X()` or `Rec.X()` can mean inside `object_name`, or
/// `None` when `object` is neither.
///
/// `this` is the object itself. `Rec` is the table's own record in a table
/// or table extension and the source table's record in a page or page
/// extension. A procedure of a record can sit in the table or in any table
/// extension of it, so the extensions are targets too.
fn self_targets(
    object: &str,
    object_kind: ObjectKind,
    object_name: &str,
    symbols: &SymbolIndex,
) -> Option<Vec<(ObjectKind, String)>> {
    if object.eq_ignore_ascii_case("this") {
        return Some(vec![(object_kind, object_name.to_string())]);
    }
    if !object.eq_ignore_ascii_case("rec") {
        return None;
    }
    let find = |kind: ObjectKind, name: &str| {
        symbols
            .get_by_name(name)
            .into_iter()
            .find(|entry| entry.kind == kind)
    };
    let table = match object_kind {
        ObjectKind::Table => object_name.to_string(),
        ObjectKind::TableExtension => find(object_kind, object_name)?.extends.clone()?,
        ObjectKind::Page => {
            symbols.table_property(&*find(object_kind, object_name)?, "SourceTable")?
        }
        ObjectKind::PageExtension => {
            let page = find(object_kind, object_name)?.extends.clone()?;
            symbols.table_property(
                &*find(ObjectKind::Page, page.unquote_identifier().as_ref())?,
                "SourceTable",
            )?
        }
        _ => return None,
    };
    Some(record_targets(&table, symbols))
}

/// The table `table` and every table extension of it: the objects a
/// procedure called on a record of `table` can sit in.
fn record_targets(table: &str, symbols: &SymbolIndex) -> Vec<(ObjectKind, String)> {
    let table = table.unquote_identifier().into_owned();
    let mut targets = vec![(ObjectKind::Table, table.clone())];
    targets.extend(
        symbols
            .get_extensions_of(&table)
            .into_iter()
            .filter(|entry| entry.kind == ObjectKind::TableExtension)
            .map(|entry| (ObjectKind::TableExtension, entry.name.clone())),
    );
    targets
}

/// Add edges from `caller_id` to table `table`'s OnBefore/OnAfter event of
/// `op` and to every subscriber of those events.
fn link_record_op_events(
    caller_id: NodeId,
    table: &str,
    op: RecordOp,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    let (before_event, after_event) = record_op_event_names(op);
    for event_name in &[before_event, after_event] {
        let event_key = NodeKey::Event(
            ObjectKind::Table,
            table.identifier_key(),
            event_name.identifier_key(),
        );
        if let Some(event_id) = CallGraph::node_id_for(insight, &event_key) {
            call_graph.add_trigger(caller_id, event_id);
            // Record-trigger events execute subscribers just like
            // explicitly published events. Previously the graph
            // stopped at the implicit OnBefore/OnAfter event node,
            // dropping the rest of the event stack.
            link_event_subscribers(caller_id, event_id, call_graph);
        }
    }
}

/// Add a trigger edge from `caller_id` to the table trigger that `op` runs
/// when its `RunTrigger` argument is true: `Insert(true)` runs `OnInsert`,
/// `Modify(true)` and `ModifyAll(..., true)` run `OnModify`, `Delete(true)`
/// and `DeleteAll(true)` run `OnDelete`.
fn link_record_trigger(
    caller_id: NodeId,
    table: &str,
    op: RecordOp,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    let trigger = match op {
        RecordOp::Insert => "oninsert",
        RecordOp::Modify | RecordOp::ModifyAll => "onmodify",
        RecordOp::Delete | RecordOp::DeleteAll => "ondelete",
        RecordOp::Validate | RecordOp::Rename => return,
    };
    let key = NodeKey::Procedure(
        ObjectKind::Table,
        table.unquote_identifier().identifier_key(),
        trigger.to_string(),
    );
    if let Some(trigger_id) = CallGraph::node_id_for(insight, &key) {
        call_graph.add_trigger(caller_id, trigger_id);
    }
}

/// Resolve the graph node that owns a callable AL member body.
///
/// Regular procedures/triggers, event publishers, and event subscribers are
/// deliberately distinct insight nodes, but all three can contain executable
/// AL and therefore need call edges.
pub(super) fn callable_node_id(
    insight: &InsightGraph,
    object_kind: ObjectKind,
    object_name: &str,
    procedure_name: &str,
) -> Option<NodeId> {
    let object = object_name.identifier_key();
    let member = procedure_name.identifier_key();
    [
        NodeKey::Subscriber(object_kind, object.clone(), member.clone()),
        NodeKey::Event(object_kind, object.clone(), member.clone()),
        NodeKey::Procedure(object_kind, object, member),
    ]
    .iter()
    .find_map(|key| CallGraph::node_id_for(insight, key))
}

/// Add over-approximated `caller → subscriber` edges for an event publish site.
///
/// Firing an event runs every `[EventSubscriber]` bound to it, so for
/// reachability the publishing procedure can reach each subscriber handler
/// The subscriber → event `EventSubscription` edges are already in
/// `call_graph` (added by [`CallGraph::build_from_insight`]); we read them via
/// [`CallGraph::subscribers_of`] and add the forward indirect edges.
pub(super) fn link_event_subscribers(
    caller_id: NodeId,
    event_id: NodeId,
    call_graph: &mut CallGraph,
) {
    let subscribers = call_graph.subscribers_of(event_id);
    for sub_id in subscribers {
        call_graph.add_indirect_call(caller_id, sub_id);
    }
}

/// Find every codeunit whose `implements` clause names `interface_name`.
///
/// A call through an
/// `Interface "IFoo"`-typed variable can land in any implementor at runtime,
/// so all of them are returned (the over-approximation). Interface names are
/// compared case-insensitively after stripping the quotes that the symbol
/// extractor preserves verbatim.
pub(super) fn find_interface_implementors(
    symbols: &SymbolIndex,
    interface_name: &str,
) -> Vec<Arc<SymbolEntry>> {
    let target = interface_name.unquote_identifier();
    symbols
        .get_by_kind(ObjectKind::Codeunit)
        .into_iter()
        .filter(|entry| {
            entry
                .implements
                .iter()
                .any(|iface| iface.unquote_identifier().is_identifier(&target))
        })
        .collect()
}

/// Reach each implementer's interface procedures from the interface.
///
/// The interface dispatches to them, from a caller in a dependency when the
/// interface is a dependency's, so a workspace caller need not exist.
/// Without these edges `entrypoints` lists every implementer procedure.
pub fn link_interface_implementers(
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) {
    for entry in symbols.get_by_kind(ObjectKind::Codeunit) {
        for interface in &entry.implements {
            let interface = interface.unquote_identifier();
            let Some(from) = CallGraph::node_id_for(
                insight,
                &NodeKey::Object(ObjectKind::Interface, interface.identifier_key()),
            ) else {
                continue;
            };
            for method in symbols.interface_method_names([interface.as_ref()]) {
                let key =
                    NodeKey::Procedure(ObjectKind::Codeunit, entry.name.identifier_key(), method);
                if let Some(to) = CallGraph::node_id_for(insight, &key) {
                    call_graph.add_indirect_call(from, to);
                }
            }
        }
    }
}

/// Return the event names for a record operation.
///
/// BC table events follow the pattern: `OnBefore{Op}Event` / `OnAfter{Op}Event`.
///
/// **Hardcoded naming convention:** the `OnBefore{Op}Event` /
/// `OnAfter{Op}Event` pattern is part of the BC record runtime contract,
/// not AL language surface — Microsoft has not changed the convention since
/// the introduction of `IntegrationEvent` on tables. This is a stable ABI
/// string format. If a future BC
/// release introduces a new table-event naming scheme (e.g.
/// `OnValidateField{Op}`) this function will need extending — at which
/// point the right move is to derive the patterns from a symbol scan of
/// real `IntegrationEvent` attributes on Table objects, not to chase
/// per-release additions here.
pub(super) fn record_op_event_names(op: RecordOp) -> (String, String) {
    let op_str = match op {
        RecordOp::Insert => "Insert",
        RecordOp::Modify | RecordOp::ModifyAll => "Modify",
        RecordOp::Delete | RecordOp::DeleteAll => "Delete",
        RecordOp::Validate => "Validate",
        RecordOp::Rename => "Rename",
    };
    (
        format!("OnBefore{}Event", op_str),
        format!("OnAfter{}Event", op_str),
    )
}

/// Count the number of call-suffix nodes in a tree.
///
/// Used to rank files by complexity: high-fanout files (many calls) are resolved
/// eagerly in Tier 1.
pub fn fanout_score(tree: &tree_sitter::Tree) -> usize {
    let mut count = 0;
    count_call_suffixes(tree.root_node(), &mut count);
    count
}

pub(super) fn count_call_suffixes(root: tree_sitter::Node, count: &mut usize) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "call_suffix" | "member_call_suffix" | "scope_call_suffix" => {
                *count += 1;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

/// One indexed object with its file's parse and its fanout score.
pub(super) struct ScoredObject {
    pub(super) path: std::path::PathBuf,
    /// The parse the file index holds, shared, so scoring copies no text or
    /// tree.
    pub(super) entry: std::sync::Arc<(String, tree_sitter::Tree)>,
    pub(super) info: al_source::file_index::CachedObjectInfo,
    pub(super) score: usize,
}

/// Every object of every file, not only a file's first one, with its call
/// count. In a file holding a table and then a codeunit, the codeunit's
/// procedures were never resolved (and were looked up under the table).
pub(super) fn scored_objects(
    file_index: &FileIndex,
) -> Result<Vec<ScoredObject>, SourceGraphError> {
    let mut scored = Vec::new();
    for (path, info) in indexed_objects(file_index) {
        let entry = indexed_parse(file_index, &path)?;
        let mut score = 0;
        count_call_suffixes(object_node(&entry.1, &info), &mut score);
        scored.push(ScoredObject {
            path,
            entry,
            info,
            score,
        });
    }
    Ok(scored)
}

/// Populate call edges across all workspace files.
///
/// Algorithm:
/// 1. Score each file by fanout (call count).
/// 2. Resolve Tier 1 (score >= 5 or top 20%) eagerly.
/// 3. Return the number of procedures resolved.
///
pub fn populate_workspace_call_edges(
    file_index: &FileIndex,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    let file_scores = scored_objects(file_index)?;
    if file_scores.is_empty() {
        return Ok(0);
    }

    let threshold = tier1_threshold_of(file_scores.iter().map(|object| object.score).collect());

    let mut resolved = 0;

    for ScoredObject {
        path,
        entry,
        info,
        score,
    } in &file_scores
    {
        if *score < threshold {
            continue;
        }
        let (source, tree) = (entry.0.as_str(), &entry.1);

        let ok = indexed_object_kind(path, info)?;
        let node = object_node(tree, info);

        let procedures = collect_procedure_names_from_tree(node, source.as_bytes());
        let declarations = procedures_by_name(node, source.as_bytes());
        let scope = ObjectScope::from_tree(node, tree, source, Some((file_index, path)));
        for proc_name in procedures {
            let proc_id =
                callable_node_id(insight, ok, &info.name, &proc_name).ok_or_else(|| {
                    SourceGraphError::MissingCallableNode {
                        path: path.clone(),
                        kind: ok,
                        object: info.name.clone(),
                        member: proc_name.clone(),
                    }
                })?;
            if call_graph.resolution_state(proc_id) == EdgeResolutionState::Unresolved {
                call_graph.set_resolution_state(proc_id, EdgeResolutionState::Resolving);

                populate_call_edges_from_nodes(
                    declarations
                        .get(&proc_name.identifier_key())
                        .map_or(&[], Vec::as_slice),
                    &scope,
                    ok,
                    &info.name,
                    &proc_name,
                    symbols,
                    insight,
                    call_graph,
                );

                call_graph.set_resolution_state(proc_id, EdgeResolutionState::Resolved);
                resolved += 1;
            }
        }
        resolve_object_head_calls(
            &ProcedureCalls::from_object_heads(&scope),
            ok,
            &info.name,
            symbols,
            insight,
            call_graph,
        );
    }

    Ok(resolved)
}

/// Resolve direct-call / trigger edges for **every** workspace procedure,
/// ignoring the fanout tiering used by [`populate_workspace_call_edges`].
///
/// The tiered builder only resolves high-fanout ("Tier 1") files eagerly, so a
/// procedure in a low-fanout file can have unresolved outgoing edges. That is
/// fine for the daemon's interactive queries (which resolve on demand) but
/// **not** for call-graph-based affected-test detection: a missing
/// edge there is a false negative — a test that depends on a changed procedure
/// would be silently skipped. This function walks all files and resolves any
/// procedure not already marked [`EdgeResolutionState::Resolved`], so the
/// resulting graph is complete for a backward reachability walk.
///
/// Returns the number of procedures whose edges were resolved by this call.
///
pub fn resolve_all_workspace_call_edges(
    file_index: &FileIndex,
    symbols: &SymbolIndex,
    insight: &InsightGraph,
    call_graph: &mut CallGraph,
) -> Result<usize, SourceGraphError> {
    let mut resolved = 0;

    for (path, info) in indexed_objects(file_index) {
        call_graph.note_object_walked();
        let entry = indexed_parse(file_index, &path)?;
        let (source, tree) = (entry.0.as_str(), &entry.1);
        let ok = indexed_object_kind(&path, &info)?;
        let node = object_node(tree, &info);

        let procedures = collect_procedure_names_from_tree(node, source.as_bytes());
        let declarations = procedures_by_name(node, source.as_bytes());
        let scope = ObjectScope::from_tree(node, tree, source, Some((file_index, &path)));
        for proc_name in procedures {
            let proc_id =
                callable_node_id(insight, ok, &info.name, &proc_name).ok_or_else(|| {
                    SourceGraphError::MissingCallableNode {
                        path: path.clone(),
                        kind: ok,
                        object: info.name.clone(),
                        member: proc_name.clone(),
                    }
                })?;
            if call_graph.resolution_state(proc_id) != EdgeResolutionState::Resolved {
                populate_call_edges_from_nodes(
                    declarations
                        .get(&proc_name.identifier_key())
                        .map_or(&[], Vec::as_slice),
                    &scope,
                    ok,
                    &info.name,
                    &proc_name,
                    symbols,
                    insight,
                    call_graph,
                );
                call_graph.set_resolution_state(proc_id, EdgeResolutionState::Resolved);
                resolved += 1;
            }
        }
        resolve_object_head_calls(
            &ProcedureCalls::from_object_heads(&scope),
            ok,
            &info.name,
            symbols,
            insight,
            call_graph,
        );
    }

    Ok(resolved)
}

/// Compute the Tier 1 fanout threshold.
///
/// A file is Tier 1 if its score >= 5 or its score is in the top 20%.
/// The fanout score from which an object is resolved eagerly: score 5 or
/// more, or in the top 20% of the scores.
pub(super) fn tier1_threshold_of(mut scores: Vec<usize>) -> usize {
    if scores.is_empty() {
        return 5;
    }

    scores.sort_unstable();
    let cutoff_idx = scores.len() * 8 / 10; // 80th percentile index
    let percentile_threshold = scores.get(cutoff_idx).copied().unwrap_or(5);

    // Tier 1 rule per the doc-comment: include a file if score >= 5 OR it is in
    // the top 20%. The gate downstream is `score >= threshold`; to express the
    // union we take the SMALLER of the two so either condition admits the file.
    // `.max(1)` keeps the threshold positive so a workspace of all-zero scores
    // still excludes everything.
    percentile_threshold.clamp(1, 5)
}

pub(super) fn collect_procedure_names_from_tree(
    node: tree_sitter::Node,
    source: &[u8],
) -> Vec<String> {
    let mut names = Vec::new();
    collect_procedure_names_from_node(node, source, &mut names);
    names
}

pub(super) fn collect_procedure_names_from_node(
    node: tree_sitter::Node,
    source: &[u8],
    names: &mut Vec<String>,
) {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        let mut cursor = current.walk();
        for child in current.children(&mut cursor) {
            match child.kind() {
                "procedure_declaration" | "trigger_declaration" => {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        if let Ok(text) = name_node.utf8_text(source) {
                            let name = text.unquote_identifier().into_owned();
                            if !name.is_empty() {
                                names.push(name);
                            }
                        }
                    }
                    // Don't push procedure children — we only want top-level names
                }
                _ => {
                    stack.push(child);
                }
            }
        }
    }
}
