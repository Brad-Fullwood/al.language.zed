//! Dead code detection query.
//!
//! Cross-file analysis to find unused procedures, unreferenced table fields,
//! and orphaned event subscribers. Returns a list of `UnusedSymbol` entries
//! with the reason each symbol is considered dead.

mod package;
pub use package::{dead_code_including_package, PackageDeadCodeError};

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use al_insight::calls::procedure_attribute_nodes;
use al_symbols::{events::SubscriberTarget, ObjectKind};
use al_syntax::binding::{
    is_table, object_property, table_name, CallTarget, ObjectNames, RecordScope,
};
use al_syntax::IdentifierText;
use serde::Serialize;

use al_workspace::Workspace;

use super::deps::{dependency_states, DependencyState, DependencyStatus};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UnusedKind {
    Procedure,
    Field,
    Subscriber,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UnusedReason {
    /// No references found across any workspace files.
    ZeroReferences,
    /// Event subscriber targets a publisher that no longer exists. Reported
    /// only when every dependency of the project is loaded.
    PublisherRemoved,
    /// Event subscriber targets a publisher that is not in the loaded symbols
    /// while a dependency that can declare it is absent, being indexed or
    /// unreadable. The note names those dependencies.
    PublisherUnknown,
    /// The publisher object still exists but no longer declares the event the
    /// subscriber names (removed or renamed).
    EventRemoved,
    /// No AL name references, but the table is opened through `RecordRef`
    /// somewhere in the workspace, so the field may be filled by number.
    ReflectiveAccess,
}

/// How certain the analysis is that the symbol is genuinely dead.
///
/// Static analysis over workspace source cannot prove some symbols
/// dead — table fields are reachable via `FieldRef`/`RecordRef` by number,
/// report layouts, and other extensions; public procedures are callable
/// from any dependent extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Confidence {
    /// Provably unreachable within AL semantics (e.g. a `local` procedure
    /// with zero call sites in its own object, or a subscriber whose
    /// publisher no longer exists).
    High,
    /// No workspace references found, but the symbol is reachable through
    /// channels static analysis cannot see (other extensions, FieldRef by
    /// number, report layouts, the platform).
    Medium,
    /// The symbol's container is reached through reflection (`RecordRef`,
    /// `FieldRef`), so a missing name reference says little about use, or the
    /// publisher of a subscriber is unknown. No reason to delete the symbol.
    Low,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedSymbol {
    #[serde(rename = "k")]
    pub kind: UnusedKind,
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "obj")]
    pub object: String,
    /// File path where the symbol is defined (if in workspace).
    #[serde(rename = "f", skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// 1-based.
    #[serde(rename = "l", skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub reason: UnusedReason,
    pub confidence: Confidence,
    /// For medium-confidence findings: why the symbol might still be live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub fn dead_code(workspace: &Workspace) -> Result<Vec<UnusedSymbol>, super::WorkspaceQueryError> {
    collect_unused(workspace, None)
}

struct Findings<'a> {
    rows: Vec<UnusedSymbol>,
    candidates: Option<&'a mut HashMap<super::binding::BindKey, usize>>,
}

impl Findings<'_> {
    fn member(&mut self, row: UnusedSymbol, position: impl FnOnce() -> al_syntax::SyntaxPosition) {
        if let Some(candidates) = self
            .candidates
            .as_deref_mut()
            .filter(|_| row.confidence != Confidence::High)
        {
            if let Some(uri) = row
                .file
                .as_ref()
                .and_then(|path| url::Url::from_file_path(path).ok())
            {
                let start = position();
                candidates.insert(
                    (uri.to_string(), start.line, start.character),
                    self.rows.len(),
                );
            }
        }
        self.rows.push(row);
    }
}

fn collect_unused(
    workspace: &Workspace,
    candidates: Option<&mut HashMap<super::binding::BindKey, usize>>,
) -> Result<Vec<UnusedSymbol>, super::WorkspaceQueryError> {
    let sources = crate::workspace_sources::snapshot(workspace)?;
    let mut results = Findings {
        rows: Vec::new(),
        candidates,
    };

    // The owned, sorted collection keeps borrows stable and output deterministic.
    let mut parsed_files: Vec<crate::workspace_sources::WorkspaceSource> = sources;
    parsed_files.sort_by(|a, b| a.path.cmp(&b.path));

    let mut call_uses = CallUses {
        page_tables: page_source_tables(&parsed_files),
        ..CallUses::default()
    };
    // Build member-access names once for constant-time field lookups.
    let mut all_member_access_names: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(parsed_files.len() * 16);
    for source in &parsed_files {
        call_uses.collect(workspace, source);
        all_member_access_names.extend(al_syntax::collect_member_access_names(
            &source.tree,
            &source.text,
        ));
    }

    // Procedures an interface declares, by lowercase interface name. An
    // object that `implements` the interface owns them because the interface
    // dispatches to them, never through a direct call.
    let mut interface_methods: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();
    for source in &parsed_files {
        for (object, node) in source.object_nodes() {
            if object.info.kind.eq_ignore_ascii_case("interface") {
                let mut procs = Vec::new();
                collect_procedures(node, source.text.as_bytes(), &mut procs);
                interface_methods
                    .entry(object.info.name.identifier_key())
                    .or_default()
                    .extend(procs.into_iter().map(|p| p.0.identifier_key()));
            }
        }
    }

    let reflective_tables = reflective_table_names(&parsed_files);
    let index = PublisherIndex::new(workspace, &parsed_files);

    // Keep the query on the daemon dispatch thread. Rayon worker startup made
    // this small, latency-sensitive request hang indefinitely on Windows even
    // though the same parsed inputs complete immediately in serial. The
    // path-sorted input still makes output deterministic.
    for source in &parsed_files {
        let file_path = source.path.to_string_lossy();
        let file_text = source.text.as_str();

        // Per object declaration, not per file: a file may hold several
        // objects, and walking from the root reported every one of their
        // unused members under the first object's name.
        for (object, node) in source.object_nodes() {
            let obj_info = &object.info;
            let implemented = implemented_methods(node, file_text, workspace, &interface_methods);
            // An interface declares a contract, its procedures have no body to call.
            if !obj_info.kind.eq_ignore_ascii_case("interface") {
                find_unused_procedures(
                    &file_path,
                    file_text,
                    node,
                    &obj_info.name,
                    &call_uses,
                    &implemented,
                    &mut results,
                );
            }

            let obj_kind_lower = obj_info.kind.to_lowercase();
            let is_table = al_syntax::language_data::object_type_by_keyword(&obj_kind_lower)
                .map(|ot| ot.node_kind == "kw_table")
                .unwrap_or(false);
            if is_table {
                find_unused_fields(
                    &file_path,
                    file_text,
                    node,
                    &obj_info.name,
                    &all_member_access_names,
                    reflective_tables.contains(&obj_info.name.identifier_key()),
                    &mut results,
                );
            }

            find_orphaned_subscribers(
                &file_path,
                file_text,
                node,
                &obj_info.name,
                &index,
                &mut results.rows,
            );
        }
    }

    Ok(results.rows)
}

/// Who calls what, collected once over the workspace.
///
/// A call is filed by its receiver. An unqualified call, or one through
/// `this`, `CurrPage`, `CurrReport` or `CurrXMLport`, belongs to the object
/// that contains it. A call through a variable whose declared type is known
/// belongs to that object name. Any other receiver (`Rec`, a chained call, an
/// unknown name) could be any object, so it keeps every procedure of that name
/// alive. A procedure's call to itself is not a use, unless the object has
/// another procedure of the same name (an overload).
///
/// A call without an argument list is filed the same way. Where `with` or an
/// implicit record can give the name another meaning, every procedure it can
/// mean counts as used.
#[derive(Default)]
struct CallUses {
    /// Page name to the name of its source table, for the pages of the
    /// workspace. Both are identifier keys.
    page_tables: std::collections::HashMap<String, String>,
    /// (object key, procedure) for calls inside the object itself.
    own: std::collections::HashSet<(String, String)>,
    /// (object name, procedure) for calls through a variable of that type.
    named: std::collections::HashSet<(String, String)>,
    /// Implicit records can only reach a table or its extensions. A codeunit
    /// may have the same name and procedure as the source table.
    implicit_table_calls: HashMap<String, HashSet<String>>,
    /// Procedure names called through a receiver that does not resolve.
    any: std::collections::HashSet<String>,
    /// (object key, procedure) for unresolved calls made inside the object.
    any_own: std::collections::HashSet<(String, String)>,
}

/// The source table of each page of the workspace, by identifier key.
fn page_source_tables(
    sources: &[crate::workspace_sources::WorkspaceSource],
) -> std::collections::HashMap<String, String> {
    sources
        .iter()
        .flat_map(|source| {
            source.object_nodes().filter_map(|(object, node)| {
                let table = object_property(node, source.text.as_bytes(), "SourceTable")?;
                Some((object.info.name.identifier_key(), table.identifier_key()))
            })
        })
        .collect()
}

/// Identifies one object declaration in the workspace.
fn object_key(path: &std::path::Path, object: tree_sitter::Node<'_>) -> String {
    format!("{}#{}", path.display(), object.start_byte())
}

/// Receivers that name the object the call is written in.
const SELF_RECEIVERS: [&str; 4] = ["this", "currpage", "currreport", "currxmlport"];

/// How a call names its target object.
enum Receiver {
    /// No receiver: the call may also target an implicit record.
    Bare,
    /// An explicit self receiver.
    Own,
    /// A simple name such as `Cust` in `Cust.Touch()`.
    Name(String),
    /// A chained or computed receiver.
    Unknown,
}

impl CallUses {
    fn collect(
        &mut self,
        workspace: &Workspace,
        source: &crate::workspace_sources::WorkspaceSource,
    ) {
        let text = source.text.as_str();
        let bytes = text.as_bytes();
        let root = source.tree.root_node();
        let uri = url::Url::from_file_path(&source.path).ok();
        let resolver = al_syntax::TypeResolver::new(&source.tree, text);
        let mut implicit_tables = HashMap::new();
        let objects: Vec<tree_sitter::Node<'_>> =
            source.object_nodes().map(|(_, node)| node).collect();
        let mut var_cache: std::collections::HashMap<
            usize,
            std::collections::HashMap<String, String>,
        > = std::collections::HashMap::new();
        let mut overloads: std::collections::HashMap<usize, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        let mut is_recursive = |object: tree_sitter::Node<'_>,
                                declaration: Option<tree_sitter::Node<'_>>,
                                name: &String| {
            declaration
                .and_then(|declaration| declaration_name(declaration, bytes))
                .is_some_and(|declared| declared == *name)
                && !overloads
                    .entry(object.start_byte())
                    .or_insert_with(|| overloaded_names(object, bytes))
                    .contains(name)
        };

        for (name, range) in al_syntax::collect_call_sites(&source.tree, text) {
            let Some(object) = objects
                .iter()
                .copied()
                .find(|o| o.start_byte() <= range.start_byte && range.end_byte <= o.end_byte())
            else {
                continue;
            };
            let Some(node) = root.descendant_for_byte_range(range.start_byte, range.end_byte)
            else {
                continue;
            };
            let key = object_key(&source.path, object);
            let declaration = enclosing_declaration(object, node);
            match call_receiver(node, bytes) {
                receiver @ (Receiver::Bare | Receiver::Own) => {
                    // ObjectNames covers calls without parentheses. For Foo(),
                    // use the same implicit record scope as member resolution.
                    if let (Receiver::Bare, Some(uri)) = (receiver, &uri) {
                        let scope = declaration.unwrap_or(node);
                        let tables = implicit_tables.entry(scope.id()).or_insert_with(|| {
                            crate::resolution::members::implicit_tables(
                                workspace, uri, &resolver, scope,
                            )
                        });
                        for table in tables.iter() {
                            self.implicit_table_calls
                                .entry(table.identifier_key())
                                .or_default()
                                .insert(name.clone());
                        }
                    }
                    if !is_recursive(object, declaration, &name) {
                        self.own.insert((key, name));
                    }
                }
                Receiver::Name(receiver) => {
                    let scope = declaration.unwrap_or(object);
                    let vars = var_cache
                        .entry(scope.start_byte())
                        .or_insert_with(|| variable_types(object, declaration, text));
                    match vars.get(&receiver) {
                        Some(target) => {
                            self.named.insert((target.clone(), name));
                        }
                        None => {
                            self.any.insert(name.clone());
                            self.any_own.insert((key, name));
                        }
                    }
                }
                Receiver::Unknown => {
                    self.any.insert(name.clone());
                    self.any_own.insert((key, name));
                }
            }
        }

        for &object in &objects {
            let key = object_key(&source.path, object);
            let found = ObjectNames::new(object, text).in_object();
            for (declaration, implicit, call) in found.into_iter().flat_map(|found| {
                let (declaration, records) = (found.declaration, found.records);
                found
                    .calls
                    .into_iter()
                    .map(move |call| (declaration, records.clone(), call))
            }) {
                let name = call.name.identifier_key();
                let mut type_of = |receiver: &str| {
                    let scope = declaration.unwrap_or(object);
                    var_cache
                        .entry(scope.start_byte())
                        .or_insert_with(|| variable_types(object, declaration, text))
                        .get(receiver)
                        .cloned()
                };
                let (records, own) = match call.target {
                    CallTarget::Bare { records, own } => (records, own),
                    CallTarget::Member(None) => {
                        self.any.insert(name);
                        continue;
                    }
                    CallTarget::Member(Some(receiver)) => {
                        let receiver = al_syntax::clean_identifier(
                            receiver.utf8_text(bytes).unwrap_or_default(),
                        )
                        .identifier_key();
                        if SELF_RECEIVERS.contains(&receiver.as_str()) {
                            (Vec::new(), true)
                        } else if let Some(target) = type_of(&receiver) {
                            self.named.insert((target, name));
                            continue;
                        } else if !matches!(receiver.as_str(), "rec" | "xrec") {
                            self.any.insert(name);
                            continue;
                        } else if is_table(object) {
                            let table = table_name(object, bytes).unwrap_or_default();
                            (vec![RecordScope::Table(table)], false)
                        } else {
                            if implicit.is_empty() {
                                self.any.insert(name);
                                continue;
                            }
                            (implicit, false)
                        }
                    }
                };
                for record in records {
                    let target = match record {
                        RecordScope::With(value) => {
                            type_of(&al_syntax::clean_identifier(&value).identifier_key())
                        }
                        RecordScope::Table(object) | RecordScope::Base(object) => {
                            Some(object.identifier_key())
                        }
                        RecordScope::SourceTableOf(page) => {
                            self.page_tables.get(&page.identifier_key()).cloned()
                        }
                    };
                    match target {
                        Some(target) => self.named.insert((target, name.clone())),
                        None => self.any.insert(name.clone()),
                    };
                }
                if own && !is_recursive(object, declaration, &name) {
                    self.own.insert((key.clone(), name));
                }
            }
        }
    }

    /// Whether `procedure` of the object `key` (named by `targets`) is called.
    /// A `local` procedure counts only calls made inside its own object.
    fn is_used(&self, key: &str, targets: &[String], procedure: &str, is_local: bool) -> bool {
        let own = (key.to_string(), procedure.to_string());
        if self.own.contains(&own) || self.any_own.contains(&own) {
            return true;
        }
        if is_local {
            return false;
        }
        self.any.contains(procedure)
            || targets
                .iter()
                .any(|t| self.named.contains(&(t.clone(), procedure.to_string())))
    }
}

/// The procedure or trigger declaration of `object` that contains `node`.
/// Goes down from the object, because each `Node::parent` searches from the
/// root of the tree.
fn enclosing_declaration<'a>(
    object: tree_sitter::Node<'a>,
    node: tree_sitter::Node<'a>,
) -> Option<tree_sitter::Node<'a>> {
    let mut current = object;
    while current != node {
        current = current.child_with_descendant(node)?;
        if matches!(
            current.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration"
        ) {
            return Some(current);
        }
    }
    None
}

fn declaration_name(declaration: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let name = declaration
        .child_by_field_name("name")?
        .utf8_text(source)
        .ok()?;
    Some(al_syntax::clean_identifier(name).identifier_key())
}

/// Lowercase names declared by more than one procedure of `object`.
fn overloaded_names(
    object: tree_sitter::Node<'_>,
    source: &[u8],
) -> std::collections::HashSet<String> {
    let mut procs = Vec::new();
    collect_procedures(object, source, &mut procs);
    let mut seen = std::collections::HashSet::new();
    procs
        .into_iter()
        .map(|p| p.0.identifier_key())
        .filter(|name| !seen.insert(name.clone()))
        .collect()
}

/// The receiver of the call whose name is `node`.
fn call_receiver(node: tree_sitter::Node<'_>, source: &[u8]) -> Receiver {
    let name = match node.parent() {
        Some(parent) if parent.kind() == "name" => parent,
        _ => node,
    };
    let Some(parent) = name.parent() else {
        return Receiver::Unknown;
    };
    let receiver = match parent.kind() {
        "member_call_suffix" => match parent.prev_named_sibling() {
            Some(prev) if prev.kind() == "primary_expression" => prev,
            _ => return Receiver::Unknown,
        },
        "scope_call_suffix" => return Receiver::Unknown,
        // A section head such as `field(X; Mgt.Foo())`, an index and a list
        // keep flat tokens: the receiver is the token before the `.`.
        "parenthesized_block" | "bracketed_block" => match node.prev_sibling() {
            Some(dot) if dot.utf8_text(source).is_ok_and(|t| t == ".") => {
                match dot.prev_sibling() {
                    Some(prev) => prev,
                    None => return Receiver::Unknown,
                }
            }
            _ => return Receiver::Bare,
        },
        _ => return Receiver::Bare,
    };
    let Ok(text) = receiver.utf8_text(source) else {
        return Receiver::Unknown;
    };
    let text = text.trim();
    let is_simple = text.starts_with('"') && text.ends_with('"') && text.len() > 1
        || text.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !is_simple || text.is_empty() {
        return Receiver::Unknown;
    }
    let lower = al_syntax::clean_identifier(text).identifier_key();
    if SELF_RECEIVERS.contains(&lower.as_str()) {
        Receiver::Own
    } else {
        Receiver::Name(lower)
    }
}

/// Variable name to lowercase object name for the record and object typed
/// variables visible in `declaration`: its own, then the object's globals.
fn variable_types(
    object: tree_sitter::Node<'_>,
    declaration: Option<tree_sitter::Node<'_>>,
    text: &str,
) -> std::collections::HashMap<String, String> {
    let (records, objects) = al_insight::calls::object_global_var_types(object, text);
    let mut vars: std::collections::HashMap<String, String> = records;
    vars.extend(objects);
    if let Some(declaration) = declaration {
        vars.extend(al_insight::calls::procedure_var_types_in_node(
            declaration,
            text,
        ));
        vars.extend(al_insight::calls::procedure_object_var_types_in_node(
            declaration,
            text,
        ));
    }
    vars.into_iter()
        .map(|(name, target)| {
            (
                name.identifier_key(),
                al_syntax::clean_identifier(&target).identifier_key(),
            )
        })
        .collect()
}

/// The lowercase name after `extends` in an extension object's header.
pub(crate) fn extends_target(object: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    let mut cursor = object.walk();
    let clause = object.children(&mut cursor).find(|c| {
        c.kind() == "implements_clause"
            && c.child(0)
                .and_then(|k| k.utf8_text(text.as_bytes()).ok())
                .is_some_and(|k| k.eq_ignore_ascii_case("extends"))
    })?;
    let name = clause
        .child_by_field_name("name")
        .or_else(|| clause.named_child(1))?;
    let name = name.utf8_text(text.as_bytes()).ok()?;
    Some(al_syntax::clean_identifier(name).identifier_key())
}

fn find_unused_procedures(
    file_path: &str,
    file_text: &str,
    object: tree_sitter::Node<'_>,
    object_name: &str,
    call_uses: &CallUses,
    implemented: &std::collections::HashSet<String>,
    results: &mut Findings<'_>,
) {
    let source = file_text.as_bytes();
    let mut procs = Vec::new();

    collect_procedures(object, source, &mut procs);
    let key = object_key(std::path::Path::new(file_path), object);
    let mut targets = vec![object_name.identifier_key()];
    targets.extend(extends_target(object, file_text));
    let implicit_calls = if is_table(object) {
        table_name(object, source)
            .and_then(|table| call_uses.implicit_table_calls.get(&table.identifier_key()))
    } else {
        None
    };

    for (proc_name, is_event, line, is_local, name_node) in &procs {
        // Skip event publishers — they're entry points
        if *is_event {
            continue;
        }

        let lname = proc_name.identifier_key();
        // An interface implementation is called through the interface.
        if implemented.contains(&lname) {
            continue;
        }
        // A `local` procedure is callable only inside its own object, so a
        // same-named call elsewhere does not keep it alive.
        let referenced = call_uses.is_used(&key, &targets, &lname, *is_local)
            || (!*is_local && implicit_calls.is_some_and(|calls| calls.contains(&lname)));

        if !referenced {
            // Locality decides confidence. A `local` procedure with
            // zero call sites is provably dead; a public one may be called
            // by dependent extensions we can't see.
            let (confidence, note) = if *is_local {
                (Confidence::High, None)
            } else {
                (
                    Confidence::Medium,
                    Some(
                        "public procedure — may be called by other extensions \
                         or the platform; verify before removing"
                            .to_string(),
                    ),
                )
            };
            results.member(
                UnusedSymbol {
                    kind: UnusedKind::Procedure,
                    name: proc_name.clone(),
                    object: object_name.to_string(),
                    file: Some(file_path.to_string()),
                    line: Some(*line),
                    reason: UnusedReason::ZeroReferences,
                    confidence,
                    note,
                },
                || al_syntax::ts_range_to_syntax(&name_node.range(), source).start,
            );
        }
    }
}

/// Lowercase names of the procedures the interfaces named in the object's
/// `implements` clause declare. Workspace interfaces come from
/// `interface_methods`, interfaces from dependencies from the symbol index.
fn implemented_methods(
    object: tree_sitter::Node<'_>,
    text: &str,
    workspace: &Workspace,
    interface_methods: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> std::collections::HashSet<String> {
    let mut methods = std::collections::HashSet::new();
    let mut cursor = object.walk();
    let children: Vec<tree_sitter::Node<'_>> = object.children(&mut cursor).collect();
    for (index, clause) in children.iter().enumerate() {
        if clause.kind() != "implements_clause" {
            continue;
        }
        // The grammar reuses this node for `extends`: only `implements` counts.
        let is_implements = clause
            .child(0)
            .and_then(|k| k.utf8_text(text.as_bytes()).ok())
            .is_some_and(|k| k.eq_ignore_ascii_case("implements"));
        if !is_implements {
            continue;
        }
        let mut names = Vec::new();
        al_syntax::walk_tree(*clause, &mut |n| {
            if n.kind() == "name" {
                if let Ok(t) = n.utf8_text(text.as_bytes()) {
                    names.push(al_syntax::clean_identifier(t).identifier_key());
                }
            }
        });
        // The clause holds the first interface only. `, IBar` follows it as
        // sibling `comma` and name tokens up to the object body.
        for sibling in &children[index + 1..] {
            match sibling.kind() {
                "comma" | "," => {}
                "identifier" | "quoted_identifier" | "name" => {
                    if let Ok(t) = sibling.utf8_text(text.as_bytes()) {
                        names.push(al_syntax::clean_identifier(t).identifier_key());
                    }
                }
                _ => break,
            }
        }
        for name in names {
            if let Some(found) = interface_methods.get(&name) {
                methods.extend(found.iter().cloned());
            }
            methods.extend(workspace.symbols.interface_method_names([name.as_str()]));
        }
    }
    methods
}

fn collect_procedures<'tree>(
    root: tree_sitter::Node<'tree>,
    source: &[u8],
    procs: &mut Vec<(String, bool, u32, bool, tree_sitter::Node<'tree>)>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "event_procedure_declaration"
        ) {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Ok(name) = name_node.utf8_text(source) {
                    let name = al_syntax::clean_identifier(name);
                    let line = al_syntax::procedure_keyword_row(node)
                        .unwrap_or_else(|| node.start_position().row)
                        as u32
                        + 1;

                    let is_event = is_framework_invoked_procedure(node, source);

                    // A `local` procedure is callable only inside its own
                    // object, which drives the confidence of a zero-reference
                    // finding. `internal` is callable from the whole app and
                    // from apps named in `internalsVisibleTo`.
                    let is_local = node_has_local_modifier(node, source);

                    procs.push((name, is_event, line, is_local, name_node));
                }
            }
            // Do not recurse into procedure body
            continue;
        }

        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

fn node_has_local_modifier(node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Ok(text) = child.utf8_text(source) {
            if text.eq_ignore_ascii_case("local") {
                return true;
            }
            if text.eq_ignore_ascii_case("procedure") {
                break;
            }
        }
    }
    false
}

/// True when the procedure is invoked by a framework, not by a direct AL call:
/// an event **publisher** (`[IntegrationEvent]`/`[BusinessEvent]`), an event
/// **subscriber** (`[EventSubscriber]` — dispatched by the event system, never
/// called directly), a **test** method (`[Test]`, runner-invoked), or a test
/// **handler** (`[…Handler]`, invoked by the test runtime). Such procedures have
/// zero textual call sites by design, so the unused-procedure pass must skip
/// them — otherwise it reports the single most common BC extension pattern
/// (subscriber codeunits) as provably dead. Genuinely-orphaned
/// subscribers are still surfaced by `find_orphaned_subscribers`.
fn is_framework_invoked_procedure(node: tree_sitter::Node, source: &[u8]) -> bool {
    procedure_attribute_nodes(node, source).any(|(name, _)| {
        is_publisher(name)
            || name.eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER)
            || name.eq_ignore_ascii_case("Test")
            || name.eq_ignore_ascii_case("TestPermissions")
            || name.to_ascii_lowercase().ends_with("handler")
    })
}

fn find_unused_fields(
    file_path: &str,
    file_text: &str,
    object: tree_sitter::Node<'_>,
    object_name: &str,
    all_member_access_names: &std::collections::HashSet<String>,
    reached_by_record_ref: bool,
    results: &mut Findings<'_>,
) {
    let fields = collect_table_fields(object, file_text);
    let local_primary_names = al_syntax::collect_primary_expression_names_under(object, file_text);
    let key_fields = key_field_names(object, file_text);

    for (field_name, line, start) in &fields {
        let field_key = field_name.identifier_key();
        // A field in a `key(...)` is used by the table's sorting and filtering.
        let referenced = all_member_access_names.contains(&field_key)
            || local_primary_names.contains(&field_key)
            || key_fields.contains(&field_key);

        if !referenced {
            // Report layouts and dependent extensions are not visible to this
            // analysis. A table opened through RecordRef is filled by field
            // number, which is not visible either.
            let (reason, confidence, note) = if reached_by_record_ref {
                (
                    UnusedReason::ReflectiveAccess,
                    Confidence::Low,
                    "no AL name references, but this table is opened through \
                     RecordRef/FieldRef in the workspace, which reads and writes \
                     fields by number (reflective access)"
                        .to_string(),
                )
            } else {
                (
                    UnusedReason::ZeroReferences,
                    Confidence::Medium,
                    "no AL name references, but fields can be read via \
                     FieldRef/RecordRef by number, report layouts, or other \
                     extensions — verify before removing"
                        .to_string(),
                )
            };
            results.member(
                UnusedSymbol {
                    kind: UnusedKind::Field,
                    name: field_name.clone(),
                    object: object_name.to_string(),
                    file: Some(file_path.to_string()),
                    line: Some(*line),
                    reason,
                    confidence,
                    note: Some(note),
                },
                || *start,
            );
        }
    }
}

/// Lowercase names of the workspace tables that a `RecordRef` is opened on.
///
/// Recognised, on the syntax tree: `R.Open(Database::"X")`, `R.Open(<id>)`,
/// `R.GetTable(V)` and `R.Open(V)`-style calls where `V` is a `Record` variable,
/// parameter or trigger variable of table `X`, with `R` a `RecordRef`. A
/// `FieldRef` taken from such a `RecordRef` reaches the same table.
///
/// Only resolvable tables are returned. A `RecordRef` opened from an integer
/// variable, a Variant, or a parameter has no table known statically, and
/// downgrading every table in the workspace for it would hide real dead
/// fields, so those calls add nothing here.
///
/// Standard route checked: the symbol index and `TypeResolver` give declared
/// types, but nothing in them records which table a RecordRef is opened on, so
/// the call arguments are read here.
fn reflective_table_names(
    sources: &[crate::workspace_sources::WorkspaceSource],
) -> std::collections::HashSet<String> {
    let mut by_id: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    let mut table_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for source in sources {
        for (object, _) in source.object_nodes() {
            let kind = object.info.kind.to_ascii_lowercase();
            if al_syntax::language_data::object_type_by_keyword(&kind)
                .is_none_or(|ot| ot.node_kind != "kw_table")
            {
                continue;
            }
            let name = object.info.name.identifier_key();
            if let Some(id) = object.info.id {
                by_id.insert(id, name.clone());
            }
            table_names.insert(name);
        }
    }

    let mut reached = std::collections::HashSet::new();
    for source in sources {
        let text = source.text.as_str();
        let resolver = al_syntax::TypeResolver::new(&source.tree, text);
        al_syntax::walk_tree(source.tree.root_node(), &mut |node| {
            if node.kind() != "member_call_suffix" {
                return;
            }
            let Some(method) = node
                .child_by_field_name("member")
                .and_then(|n| n.utf8_text(text.as_bytes()).ok())
                .map(al_syntax::clean_identifier)
            else {
                return;
            };
            if !method.eq_ignore_ascii_case("open") && !method.eq_ignore_ascii_case("gettable") {
                return;
            }
            // Receiver: a plain variable of type RecordRef.
            let Some(receiver) = node
                .prev_sibling()
                .filter(|n| n.kind() == "primary_expression")
                .and_then(|n| n.utf8_text(text.as_bytes()).ok())
                .map(al_syntax::clean_identifier)
            else {
                return;
            };
            let at = |n: tree_sitter::Node<'_>| al_syntax::types::SyntaxPosition {
                line: n.start_position().row as u32,
                character: n.start_position().column as u32,
            };
            let is_record_ref = resolver
                .resolve_type(&receiver, at(node))
                .is_some_and(|v| v.type_name.eq_ignore_ascii_case("RecordRef"));
            if !is_record_ref {
                return;
            }
            let Some(arg) = node
                .child_by_field_name("call")
                .and_then(|args| first_argument_expression(args))
            else {
                return;
            };
            if let Some(table) = table_of_argument(arg, text, &resolver, &by_id, &table_names) {
                reached.insert(table);
            }
        });
    }
    reached
}

fn first_argument_expression(args: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = args.walk();
    let list = args
        .children(&mut cursor)
        .find(|n| n.kind() == "expression_list")?;
    let mut cursor = list.walk();
    let first = list
        .children(&mut cursor)
        .find(|n| n.kind() == "expression");
    first
}

/// The lowercase workspace table name an `Open`/`GetTable` argument names.
fn table_of_argument(
    arg: tree_sitter::Node<'_>,
    text: &str,
    resolver: &al_syntax::TypeResolver<'_>,
    by_id: &std::collections::HashMap<i64, String>,
    table_names: &std::collections::HashSet<String>,
) -> Option<String> {
    let postfix = arg
        .child(0)
        .filter(|n| n.kind() == "unary_expression")
        .and_then(|n| n.child(0))
        .filter(|n| n.kind() == "postfix_expression")?;
    let primary = postfix
        .child(0)
        .filter(|n| n.kind() == "primary_expression")?;
    let primary_text = primary.utf8_text(text.as_bytes()).ok()?;
    let scope = postfix.child(1).filter(|n| n.kind() == "scope_suffix");
    match (primary.child(0)?.kind(), scope) {
        // Database::"X"
        ("type_keyword", Some(scope)) if primary_text.eq_ignore_ascii_case("database") => {
            let member = scope.child_by_field_name("member")?;
            let name = al_syntax::clean_identifier(member.utf8_text(text.as_bytes()).ok()?)
                .identifier_key();
            table_names.contains(&name).then_some(name)
        }
        // Open(50100)
        ("integer", None) => by_id
            .get(&primary_text.trim().parse::<i64>().ok()?)
            .cloned(),
        // GetTable(Var), Var being a Record of a workspace table.
        ("name", None) => {
            let var = resolver.resolve_type(
                &al_syntax::clean_identifier(primary_text),
                al_syntax::types::SyntaxPosition {
                    line: arg.start_position().row as u32,
                    character: arg.start_position().column as u32,
                },
            )?;
            if !var.type_name.eq_ignore_ascii_case("Record") {
                return None;
            }
            let subtype = al_syntax::clean_identifier(var.type_subtype.as_deref()?);
            match subtype.trim().parse::<i64>() {
                Ok(id) => by_id.get(&id).cloned(),
                Err(_) => {
                    let name = subtype.identifier_key();
                    table_names.contains(&name).then_some(name)
                }
            }
        }
        _ => None,
    }
}

/// Lowercase names of the fields listed in the object's `key(...)` declarations.
fn key_field_names(object: tree_sitter::Node<'_>, text: &str) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    al_syntax::walk_tree(object, &mut |n| {
        if n.kind() != "key_field_list" {
            return;
        }
        let mut cursor = n.walk();
        for part in n.children(&mut cursor) {
            if matches!(part.kind(), "comma") {
                continue;
            }
            if let Ok(t) = part.utf8_text(text.as_bytes()) {
                names.insert(al_syntax::clean_identifier(t).identifier_key());
            }
        }
    });
    names
}

fn collect_table_fields(
    object: tree_sitter::Node<'_>,
    text: &str,
) -> Vec<(String, u32, al_syntax::SyntaxPosition)> {
    fn collect(
        symbols: &[al_syntax::SyntaxDocumentSymbol],
        fields: &mut Vec<(String, u32, al_syntax::SyntaxPosition)>,
    ) {
        for symbol in symbols {
            if symbol.kind == al_syntax::SyntaxSymbolKind::Field
                && symbol.detail.as_deref() == Some("field")
            {
                fields.push((
                    symbol.name.clone(),
                    symbol.range.start.line + 1,
                    symbol.selection_range.start,
                ));
            }
            if let Some(children) = symbol.children.as_deref() {
                collect(children, fields);
            }
        }
    }

    let symbols = al_syntax::extract_document_symbols_under(object, text);
    let mut fields = Vec::new();
    collect(&symbols, &mut fields);
    fields
}

/// Use the same trees as the rest of this query. The symbol index may
/// still contain workspace entries from before an unsaved edit.
struct SourcePublisher<'a> {
    name: &'a str,
    node: tree_sitter::Node<'a>,
    text: &'a str,
    events: OnceCell<HashSet<String>>,
}

struct PublisherIndex<'a> {
    workspace: &'a Workspace,
    sources: Vec<SourcePublisher<'a>>,
    by_id: HashMap<(ObjectKind, i32), usize>,
    by_name: HashMap<(ObjectKind, String), usize>,
    /// Read once, when a publisher is not found.
    dependencies: OnceCell<Option<Vec<DependencyStatus>>>,
}

impl<'a> PublisherIndex<'a> {
    fn new(
        workspace: &'a Workspace,
        files: &'a [crate::workspace_sources::WorkspaceSource],
    ) -> Self {
        let mut sources = Vec::with_capacity(files.len());
        let mut by_id = HashMap::with_capacity(files.len());
        let mut by_name = HashMap::with_capacity(files.len());
        for file in files {
            for (object, node) in file.object_nodes() {
                let index = sources.len();
                by_id.insert((object.kind, object.normalized_id), index);
                by_name.insert((object.kind, object.info.name.identifier_key()), index);
                sources.push(SourcePublisher {
                    name: &object.info.name,
                    node,
                    text: &file.text,
                    events: OnceCell::new(),
                });
            }
        }
        Self {
            workspace,
            sources,
            by_id,
            by_name,
            dependencies: OnceCell::new(),
        }
    }

    fn source(&self, kind: ObjectKind, target: &SubscriberTarget) -> Option<&SourcePublisher<'a>> {
        let index = match target.id {
            Some(id) => self.by_id.get(&(kind, id)),
            None => self.by_name.get(&(kind, target.object.identifier_key())),
        }?;
        self.sources.get(*index)
    }

    fn dependency(
        &self,
        kind: ObjectKind,
        target: &SubscriberTarget,
    ) -> Option<std::sync::Arc<al_symbols::SymbolEntry>> {
        let find = |symbols: &al_symbols::SymbolIndex| {
            let entries = match target.id {
                Some(id) => symbols.get_by_id(kind, id),
                None => symbols.get_by_name(&target.object),
            };
            entries.into_iter().find(|entry| {
                entry.kind == kind
                    && !al_symbols::source_availability::is_workspace_package(&entry.package)
            })
        };
        find(&self.workspace.symbols)
            .or_else(|| find(self.workspace.older_publisher_symbols()?.as_ref()))
    }

    fn dependencies(&self) -> Option<&[DependencyStatus]> {
        self.dependencies
            .get_or_init(|| dependency_states(self.workspace))
            .as_deref()
    }

    /// Why an object that is not found can still exist. `None` when the index
    /// holds the source of the project and all its dependencies.
    fn missing_object_reason(&self) -> Option<String> {
        let Some(dependencies) = self.dependencies() else {
            return Some("the dependencies in app.json are not loaded".to_string());
        };
        let open: Vec<String> = dependencies
            .iter()
            .filter(|dependency| dependency.state != DependencyState::Complete)
            .map(ToString::to_string)
            .collect();
        if !open.is_empty() {
            return Some(format!(
                "not all dependencies are loaded: {}",
                open.join(", ")
            ));
        }
        (!self.workspace.file_index.is_complete())
            .then(|| "source files of the project are missing from the index".to_string())
    }

    /// Why an event that `package` does not declare can still exist: an older
    /// version is loaded than the project asks for.
    fn missing_event_reason(&self, package: &str) -> Option<String> {
        self.dependencies()?
            .iter()
            .find(|dependency| {
                dependency.name.eq_ignore_ascii_case(package)
                    && dependency.state != DependencyState::Complete
            })
            .map(|dependency| format!("the publisher's package is not loaded: {dependency}"))
    }
}

fn find_orphaned_subscribers(
    file_path: &str,
    file_text: &str,
    object: tree_sitter::Node<'_>,
    object_name: &str,
    index: &PublisherIndex<'_>,
    results: &mut Vec<UnusedSymbol>,
) {
    let source = file_text.as_bytes();
    let mut subscribers = Vec::new();

    collect_event_subscribers(object, source, &mut subscribers);

    for Subscription {
        procedure: proc_name,
        target,
        line,
    } in &subscribers
    {
        let Some(kind) = target.kind else { continue };
        if target.object.is_empty() {
            continue;
        }

        let publisher = index.source(kind, target);
        let symbol = if publisher.is_none() {
            index.dependency(kind, target)
        } else {
            None
        };
        let target_object = publisher
            .map(|p| p.name)
            .or_else(|| symbol.as_ref().map(|entry| entry.name.as_str()))
            .unwrap_or(&target.object);
        let target_event = &target.event;

        let mut report = |reason, confidence, note| {
            results.push(UnusedSymbol {
                kind: UnusedKind::Subscriber,
                name: proc_name.clone(),
                object: object_name.to_string(),
                file: Some(file_path.to_string()),
                line: Some(*line),
                reason,
                confidence,
                note,
            });
        };
        let unknown = |why: String| {
            (
                UnusedReason::PublisherUnknown,
                Confidence::Low,
                Some(format!("'{target_object}': {why}")),
            )
        };

        if publisher.is_none() && symbol.is_none() {
            let (reason, confidence, note) = match index.missing_object_reason() {
                Some(why) => unknown(why),
                None => (UnusedReason::PublisherRemoved, Confidence::High, None),
            };
            report(reason, confidence, note);
            continue;
        }

        // Tables, pages and other types can have platform-generated events
        // absent from source and from the package's list of methods.
        if target_event.is_empty() || kind != ObjectKind::Codeunit {
            continue;
        }
        let published = match publisher {
            Some(publisher) => publisher
                .events
                .get_or_init(|| collect_declared_event_names(publisher.node, publisher.text))
                .contains(&target_event.identifier_key()),
            None => symbol.as_ref().is_some_and(|entry| {
                entry.methods.iter().any(|method| {
                    method.name.is_identifier(target_event)
                        && method
                            .attributes
                            .iter()
                            .any(|attr| is_publisher(&attr.name))
                })
            }),
        };
        if !published {
            let why = symbol
                .as_ref()
                .and_then(|entry| index.missing_event_reason(&entry.package));
            let (reason, confidence, note) = why.map_or_else(
                || {
                    (
                        UnusedReason::EventRemoved,
                        Confidence::High,
                        Some(format!(
                            "'{target_object}' no longer publishes '{target_event}'"
                        )),
                    )
                },
                unknown,
            );
            report(reason, confidence, note);
        }
    }
}

fn is_publisher(name: &str) -> bool {
    al_symbols::EventType::from_attribute(name).is_some()
}

fn collect_declared_event_names(
    object: tree_sitter::Node<'_>,
    text: &str,
) -> std::collections::HashSet<String> {
    let source = text.as_bytes();
    let mut names = std::collections::HashSet::new();
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "event_procedure_declaration" | "event_declaration"
        ) {
            if procedure_attribute_nodes(node, source).any(|(name, _)| is_publisher(name)) {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                {
                    names.insert(name.unquote_identifier().identifier_key());
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    names
}

struct Subscription {
    procedure: String,
    target: SubscriberTarget,
    line: u32,
}

fn collect_event_subscribers(
    object: tree_sitter::Node<'_>,
    source: &[u8],
    subscribers: &mut Vec<Subscription>,
) {
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "event_procedure_declaration" | "event_declaration"
        ) {
            if let Some(target) = procedure_attribute_nodes(node, source)
                .find_map(|(_, attr)| al_syntax::event_subscriber_attribute(attr, source))
            {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                {
                    subscribers.push(Subscription {
                        procedure: al_syntax::clean_identifier(name),
                        target: target.into(),
                        line: al_syntax::procedure_keyword_row(node)
                            .unwrap_or_else(|| node.start_position().row)
                            as u32
                            + 1,
                    });
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;
    use std::path::PathBuf;

    fn workspace_with_files(files: Vec<(&str, &str)>) -> Workspace {
        let ws = Workspace::new();
        for (name, content) in files {
            ws.file_index
                .add_file(PathBuf::from(name), content.to_string());
        }
        ws
    }

    /// A project without dependencies, so a publisher that is not found in the
    /// files does not exist.
    fn project_with_files(files: Vec<(&str, &str)>) -> Workspace {
        let ws = workspace_with_files(files);
        let app_json = serde_json::from_value(serde_json::json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "name": "Project",
            "publisher": "Test",
            "version": "1.0.0.0"
        }))
        .unwrap();
        *ws.project.try_write().unwrap() = Some(al_project::project::AlProject {
            root: PathBuf::from("/src"),
            app_json,
            packages_dir: PathBuf::from("/src/.alpackages"),
            packages: Vec::new(),
            server_configs: Vec::new(),
            launch_config_error: None,
        });
        ws
    }

    const PUBLISHER_APP: &str = "22222222-2222-2222-2222-222222222222";
    const PUBLISHER_FILE: &str = "Test_Publisher App_2.0.0.0.app";

    /// A package that holds public symbols and no source: codeunit 50200
    /// `Vendor Post` with the event `OnAfterPost`.
    fn publisher_package(version: &str) -> Vec<u8> {
        use std::io::Write;
        let manifest = format!(
            r#"<?xml version="1.0"?><Package><App Id="{PUBLISHER_APP}" Name="Publisher App" Publisher="Test" Version="{version}" /></Package>"#
        );
        let symbols = r#"{"Codeunits":[{"Id":50200,"Name":"Vendor Post","Methods":[
            {"Name":"OnAfterPost","Attributes":[{"Name":"IntegrationEvent","Arguments":[]}]}]}]}"#;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in [
            ("NavxManifest.xml", manifest.as_str()),
            ("SymbolReference.json", symbols),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let mut data = Vec::from(&b"NAVX"[..]);
        data.resize(40, 0);
        data.extend(zip.finish().unwrap().into_inner());
        data
    }

    /// An extension of `Publisher App` 2.0 with three subscribers: to its
    /// event, to an event it does not have and to a codeunit it does not have.
    async fn extension_project(
        package: Option<&[u8]>,
    ) -> (tempfile::TempDir, std::sync::Arc<Workspace>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            format!(
                r#"{{"id":"11111111-1111-1111-1111-111111111111","name":"Extension","publisher":"Test",
                "version":"1.0.0.0","dependencies":[{{"id":"{PUBLISHER_APP}","name":"Publisher App",
                "publisher":"Test","version":"2.0.0.0"}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Subscriber.al"),
            r#"codeunit 50101 "Vendor Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Vendor Post", 'OnAfterPost', '', false, false)]
    local procedure Live()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Vendor Post", 'OnBeforePost', '', false, false)]
    local procedure NoEvent()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Vendor Release", 'OnAfterRelease', '', false, false)]
    local procedure NoObject()
    begin
    end;
}"#,
        )
        .unwrap();
        std::fs::create_dir(dir.path().join(".alpackages")).unwrap();
        if let Some(bytes) = package {
            copy_package(dir.path(), bytes);
        }
        let ws = std::sync::Arc::new(Workspace::new());
        al_workspace::initialize_core_workspace(&ws, dir.path())
            .await
            .unwrap();
        (dir, ws)
    }

    fn copy_package(root: &std::path::Path, bytes: &[u8]) {
        std::fs::write(root.join(".alpackages").join(PUBLISHER_FILE), bytes).unwrap();
    }

    /// Name, reason, confidence and note of every subscriber finding.
    fn subscribers(ws: &Workspace) -> Vec<(String, UnusedReason, Confidence, Option<String>)> {
        let mut rows: Vec<_> = dead_code(ws)
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == UnusedKind::Subscriber)
            .map(|row| (row.name, row.reason, row.confidence, row.note))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    fn unknown(name: &str, state: &str) -> (String, UnusedReason, Confidence, Option<String>) {
        let object = if name == "NoObject" {
            "Vendor Release"
        } else {
            "Vendor Post"
        };
        (
            name.to_string(),
            UnusedReason::PublisherUnknown,
            Confidence::Low,
            Some(format!(
                "'{object}': not all dependencies are loaded: Publisher App 2.0.0.0 ({state})"
            )),
        )
    }

    fn removed() -> Vec<(String, UnusedReason, Confidence, Option<String>)> {
        vec![
            (
                "NoEvent".to_string(),
                UnusedReason::EventRemoved,
                Confidence::High,
                Some("'Vendor Post' no longer publishes 'OnBeforePost'".to_string()),
            ),
            (
                "NoObject".to_string(),
                UnusedReason::PublisherRemoved,
                Confidence::High,
                None,
            ),
        ]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_publisher_is_unknown_until_its_package_is_loaded() {
        let (dir, ws) = extension_project(None).await;
        let all = |state| ["Live", "NoEvent", "NoObject"].map(|name| unknown(name, state));
        assert_eq!(subscribers(&ws), all("absent"));

        // The package is on disk and the index does not hold it yet.
        copy_package(dir.path(), &publisher_package("2.0.0.0"));
        assert_eq!(subscribers(&ws), all("being indexed"));

        // The same session loads it. It holds symbols only, no source.
        al_workspace::refresh_project_files(&ws).await;
        assert_eq!(subscribers(&ws), removed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_publisher_in_an_unreadable_package_is_unknown() {
        let (_dir, ws) = extension_project(Some(b"not a package")).await;
        assert_eq!(
            subscribers(&ws),
            ["Live", "NoEvent", "NoObject"].map(|name| unknown(name, "unreadable"))
        );
    }

    /// The project asks for version 2, which can have the event and the
    /// codeunit that version 1 lacks.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_publisher_in_an_older_package_is_unknown() {
        let (_dir, ws) = extension_project(Some(&publisher_package("1.0.0.0"))).await;
        let mut event = unknown("NoEvent", "absent, 1.0.0.0 is loaded");
        event.3 = Some(
            "'Vendor Post': the publisher's package is not loaded: \
             Publisher App 2.0.0.0 (absent, 1.0.0.0 is loaded)"
                .to_string(),
        );
        assert_eq!(
            subscribers(&ws),
            [event, unknown("NoObject", "absent, 1.0.0.0 is loaded")]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn older_publisher_evidence_is_isolated_and_expires_on_refresh() {
        let (dir, ws) = extension_project(Some(&publisher_package("1.0.0.0"))).await;
        assert!(ws.symbols.get_by_name("Vendor Post").is_empty());
        assert_eq!(subscribers(&ws).len(), 2);

        std::fs::remove_file(dir.path().join(".alpackages").join(PUBLISHER_FILE)).unwrap();
        al_workspace::refresh_project_files(&ws).await;
        assert_eq!(
            subscribers(&ws),
            ["Live", "NoEvent", "NoObject"].map(|name| unknown(name, "absent"))
        );

        copy_package(dir.path(), &publisher_package("2.0.0.0"));
        al_workspace::refresh_project_files(&ws).await;
        assert_eq!(ws.symbols.get_by_name("Vendor Post").len(), 1);
        assert_eq!(subscribers(&ws), removed());
    }

    #[test]
    fn a_publisher_without_a_loaded_project_is_unknown() {
        let ws = workspace_with_files(vec![(
            "/src/S.al",
            "codeunit 50101 S\n{\n    [EventSubscriber(ObjectType::Table, Database::Customer, 'OnBeforeInsertEvent', '', false, false)]\n    local procedure Handle(var Rec: Record Customer; RunTrigger: Boolean)\n    begin\n    end;\n}\n",
        )]);
        assert_eq!(
            subscribers(&ws),
            [(
                "Handle".to_string(),
                UnusedReason::PublisherUnknown,
                Confidence::Low,
                Some("'Customer': the dependencies in app.json are not loaded".to_string())
            )]
        );
    }

    /// `[InternalEvent]` declares an event that the same app subscribes to.
    #[test]
    fn an_internal_event_is_a_publisher() {
        let ws = project_with_files(vec![(
            "/src/P.al",
            r#"codeunit 50100 "Internal Publisher"
{
    [InternalEvent(false)]
    local procedure OnInternalPost()
    begin
    end;
}

codeunit 50101 "Internal Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Internal Publisher", 'OnInternalPost', '', false, false)]
    local procedure Handle()
    begin
    end;
}"#,
        )]);
        assert!(dead_code(&ws).unwrap().is_empty());
    }

    /// A file may declare several objects. An unused member belongs to the
    /// object that declares it, not to the file's first object.
    #[test]
    fn an_unused_member_of_the_second_object_in_a_file_names_that_object() {
        let ws = workspace_with_files(vec![(
            "/src/Pair.al",
            r#"table 50100 "Ship Setup"
{
    fields
    {
        field(1; "Primary Key"; Code[10]) { }
    }
}

codeunit 50101 "Ship Helper"
{
    local procedure UnusedHelper()
    begin
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();
        let finding = unused
            .iter()
            .find(|symbol| symbol.name == "UnusedHelper")
            .unwrap_or_else(|| panic!("expected the unused helper: {unused:?}"));
        assert_eq!(finding.object, "Ship Helper", "{unused:?}");
        // The table's own key field belongs to the table, not to the codeunit.
        let field = unused
            .iter()
            .find(|symbol| symbol.kind == UnusedKind::Field)
            .unwrap_or_else(|| panic!("expected the unreferenced field: {unused:?}"));
        assert_eq!(field.object, "Ship Setup", "{unused:?}");
    }

    #[test]
    fn unused_procedure_detected() {
        let ws = workspace_with_files(vec![
            (
                "/src/MyCodeunit.al",
                r#"codeunit 50100 "My Codeunit"
{
    procedure UsedProc()
    begin
    end;

    procedure UnusedHelper()
    begin
    end;
}"#,
            ),
            (
                "/src/Caller.al",
                r#"codeunit 50101 "Caller"
{
    procedure DoWork()
    var
        cu: Codeunit "My Codeunit";
    begin
        cu.UsedProc();
    end;
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            unused.iter().any(|u| u.name == "UnusedHelper"
                && u.kind == UnusedKind::Procedure
                && u.reason == UnusedReason::ZeroReferences),
            "Expected UnusedHelper to be flagged. Got: {:?}",
            unused
        );

        assert!(
            !unused.iter().any(|u| u.name == "UsedProc"),
            "UsedProc should not be flagged as unused"
        );
    }

    fn flagged(unused: &[UnusedSymbol], name: &str) -> bool {
        unused.iter().any(|u| u.name == name)
    }

    fn finding<'a>(
        unused: &'a [UnusedSymbol],
        object: &str,
        name: &str,
    ) -> Option<&'a UnusedSymbol> {
        unused
            .iter()
            .find(|u| u.object == object && u.name == name && u.kind == UnusedKind::Procedure)
    }

    const TWO_INTERFACES: &str = "interface IFoo\n{\n    procedure A();\n}\n\ninterface IBar\n{\n    procedure B();\n}\n\ncodeunit 50100 Impl implements IFoo, IBar\n{\n    procedure A()\n    begin\n    end;\n\n    procedure B()\n    begin\n    end;\n\n    internal procedure C()\n    begin\n    end;\n}\n";

    #[test]
    fn second_implemented_interface_counts() {
        let ws = workspace_with_files(vec![("/src/Impl.al", TWO_INTERFACES)]);
        let unused = dead_code(&ws).unwrap();
        assert!(finding(&unused, "Impl", "A").is_none(), "{unused:?}");
        assert!(finding(&unused, "Impl", "B").is_none(), "{unused:?}");
    }

    #[test]
    fn internal_procedure_is_not_local() {
        let ws = workspace_with_files(vec![("/src/Impl.al", TWO_INTERFACES)]);
        let unused = dead_code(&ws).unwrap();
        let c = finding(&unused, "Impl", "C").expect("C is unused");
        assert_eq!(c.confidence, Confidence::Medium);
    }

    #[test]
    fn page_calls_with_parentheses_respect_implicit_record_scope() {
        let table = r#"table 50101 Parcel
{
    fields { field(1; Id; Integer) { } }
    keys { key(PK; Id) { } }
    procedure SaveValue() begin end;
    procedure "Quoted Helper"() begin end;
    procedure Unused() begin end;
    procedure PageOnly() begin end;
}"#;
        let page = r#"page 50100 Probe
{
    PageType = Card;
    SourceTable = Parcel;
    trigger OnOpenPage()
    begin
        SaveValue();
        "Quoted Helper"();
        this.PageOnly();
    end;
    local procedure PageOnly() begin end;
}"#;
        let codeunit = r#"codeunit 50102 Parcel
{
    procedure SaveValue() begin end;
    procedure "Quoted Helper"() begin end;
}"#;
        for (directive, disabled) in [("", false), ("#pragma implicitwith disable", true)] {
            let source = format!("{directive}\n{page}");
            let ws = workspace_with_files(vec![
                ("/src/T.al", table),
                ("/src/P.al", &source),
                ("/src/C.al", codeunit),
            ]);
            let unused = dead_code(&ws).unwrap();
            for name in ["SaveValue", "Quoted Helper"] {
                let flagged_in = |file: &str| {
                    unused.iter().any(|u| {
                        u.kind == UnusedKind::Procedure
                            && u.object == "Parcel"
                            && u.name == name
                            && u.file.as_deref() == Some(file)
                    })
                };
                assert_eq!(flagged_in("/src/T.al"), disabled, "table {name}");
                assert!(flagged_in("/src/C.al"), "codeunit {name}");
            }
            assert!(finding(&unused, "Probe", "PageOnly").is_none());
            assert!(finding(&unused, "Parcel", "PageOnly").is_some());
            assert!(finding(&unused, "Parcel", "Unused").is_some());
        }
    }

    #[test]
    fn bare_page_call_with_a_same_named_local_respects_implicit_with() {
        let table = r#"table 50111 Parcel
{
    fields { field(1; Id; Integer) { } }
    keys { key(PK; Id) { } }
    procedure Priority(): Date begin exit(Today()); end;
}"#;
        // alc resolves the bare call to the table with implicit with, but
        // to the local Boolean procedure when implicit with is disabled.
        for (directive, result_type, table_unused) in [
            ("", "Date", false),
            ("#pragma implicitwith disable", "Boolean", true),
        ] {
            let page = format!(
                r#"{directive}
page 50110 Probe
{{
    PageType = Card;
    SourceTable = Parcel;
    trigger OnOpenPage()
    var
        Result: {result_type};
    begin
        Result := Priority();
    end;
    local procedure Priority(): Boolean begin exit(true); end;
}}"#
            );
            let ws = workspace_with_files(vec![("/src/T.al", table), ("/src/P.al", &page)]);
            let unused = dead_code(&ws).unwrap();
            assert_eq!(
                finding(&unused, "Parcel", "Priority").is_some(),
                table_unused,
                "{directive}: {unused:?}"
            );
            // Keep the local candidate conservatively when either could apply.
            assert!(
                finding(&unused, "Probe", "Priority").is_none(),
                "{unused:?}"
            );
        }
    }

    #[test]
    fn a_call_without_an_argument_list_counts() {
        let ws = workspace_with_files(vec![
            (
                "/src/A.al",
                r#"codeunit 50100 Helpers
{
    trigger OnRun()
    var
        N: Integer;
        Hidden: Integer;
        Parcel: Record Parcel;
    begin
        SaveValue;
        N := ReadValue + this.Qualified + Hidden;
        Parcel.Refresh;
        Parcel.Weight := 1;
    end;

    local procedure SaveValue() begin end;
    local procedure ReadValue(): Integer begin end;
    local procedure Qualified(): Integer begin end;
    local procedure Hidden(): Integer begin end;
    local procedure Weight(): Integer begin end;
    local procedure Loop() begin Loop; end;
}
"#,
            ),
            (
                "/src/T.al",
                r#"table 50100 Parcel
{
    fields { field(1; Weight; Integer) { CaptionClass = WeightCaption(); } }
    procedure Refresh() begin Rec.Touch; end;
    procedure Touch() begin Shared; end;
    procedure Idle() begin end;
    local procedure Shared() begin end;
    local procedure WeightCaption(): Text begin end;
}
"#,
            ),
            (
                "/src/X.al",
                "tableextension 50101 ParcelExt extends Parcel { procedure FromBase() begin end; procedure Alone() begin end; }",
            ),
            (
                "/src/P.al",
                "page 50100 Card { SourceTable = Parcel; layout { area(Content) { field(F; Shown) { } } } trigger OnOpenPage() begin Rec.FromBase; end; local procedure Shown(): Text begin end; }",
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        let mut found: Vec<String> = unused
            .iter()
            .filter(|unused| unused.kind == UnusedKind::Procedure)
            .map(|unused| format!("{}.{}", unused.object, unused.name))
            .collect();
        found.sort();
        // `Hidden` is a local variable, `Weight` a field, and `Loop` only
        // calls itself.
        assert_eq!(
            found,
            [
                "Helpers.Hidden",
                "Helpers.Loop",
                "Helpers.Weight",
                "Parcel.Idle",
                "ParcelExt.Alone",
            ]
        );
    }

    /// The record of the `with` and the source table of the page come from a
    /// package without source, so the names can also mean the procedures of
    /// the object.
    #[test]
    fn a_name_with_an_unknown_record_keeps_the_procedures_it_can_mean() {
        let ws = workspace_with_files(vec![(
            "/src/P.al",
            "pageextension 50100 X extends Missing { trigger OnOpenPage() var R: Record Absent; begin with R do A; B; end; local procedure A() begin end; local procedure B() begin end; procedure Other() begin end; }",
        ), (
            "/src/T.al",
            "table 50100 T { procedure B() begin end; procedure C() begin end; }",
        )]);
        let unused = dead_code(&ws).unwrap();
        let mut names: Vec<&str> = unused.iter().map(|unused| unused.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["C", "Other"], "{unused:?}");
    }

    #[test]
    fn recursive_call_does_not_mark_used() {
        let ws = workspace_with_files(vec![(
            "/src/A.al",
            "codeunit 50101 A\n{\n    local procedure Helper(n: Integer)\n    begin\n        if n > 0 then\n            Helper(n - 1);\n    end;\n}\n",
        )]);
        let unused = dead_code(&ws).unwrap();
        assert!(finding(&unused, "A", "Helper").is_some(), "{unused:?}");
    }

    #[test]
    fn member_call_on_other_object_does_not_mark_used() {
        let ws = workspace_with_files(vec![
            (
                "/src/A.al",
                "codeunit 50101 A\n{\n    procedure Helper(n: Integer)\n    begin\n    end;\n}\n",
            ),
            (
                "/src/B.al",
                "codeunit 50102 B\n{\n    procedure Run()\n    var\n        X: Codeunit \"Some Other\";\n    begin\n        X.Helper(1);\n    end;\n}\n",
            ),
            (
                "/src/C.al",
                "codeunit 50103 C\n{\n    procedure Run()\n    var\n        Y: Codeunit A;\n    begin\n        Y.Helper(1);\n    end;\n}\n",
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        // `Y: Codeunit A` keeps A.Helper alive. Remove C.al and only the call
        // through `Some Other` is left.
        assert!(finding(&unused, "A", "Helper").is_none(), "{unused:?}");
        ws.file_index.remove_file(std::path::Path::new("/src/C.al"));
        let unused = dead_code(&ws).unwrap();
        assert!(finding(&unused, "A", "Helper").is_some(), "{unused:?}");
    }

    /// Only a page named `Sales-Post` declares the event. The subscriber
    /// names `ObjectType::Codeunit`, so its publisher does not exist.
    #[test]
    fn subscriber_target_kind_is_checked() {
        let ws = project_with_files(vec![
            (
                "/src/P.al",
                "page 50100 \"Sales-Post\"\n{\n    [IntegrationEvent(false, false)]\n    procedure OnAfterPost()\n    begin\n    end;\n}\n",
            ),
            (
                "/src/S.al",
                "codeunit 50101 S\n{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::\"Sales-Post\", 'OnAfterPost', '', false, false)]\n    local procedure Handle()\n    begin\n    end;\n}\n",
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        assert!(
            unused.iter().any(|u| u.name == "Handle"
                && u.kind == UnusedKind::Subscriber
                && u.reason == UnusedReason::PublisherRemoved),
            "{unused:?}"
        );
    }

    #[test]
    fn a_publisher_named_with_its_namespace_is_found() {
        let publisher = "namespace My.Posting;\ncodeunit 50100 \"Doc. Post\"\n{\n    [IntegrationEvent(false, false)]\n    procedure OnAfterPost()\n    begin\n    end;\n}\n";
        let subscriber = |object: &str| {
            format!("namespace My.Reading;\ncodeunit 50101 S\n{{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::{object}, 'OnAfterPost', '', false, false)]\n    local procedure Handle()\n    begin\n    end;\n}}\n")
        };
        for (object, reported) in [
            (r#"My.Posting."Doc. Post""#, false),
            (r#"My.Posting."Doc. Gone""#, true),
        ] {
            let text = subscriber(object);
            let ws =
                project_with_files(vec![("/src/P.al", publisher), ("/src/S.al", text.as_str())]);
            let unused = dead_code(&ws).unwrap();
            let removed = unused
                .iter()
                .any(|u| u.name == "Handle" && u.reason == UnusedReason::PublisherRemoved);
            assert_eq!(removed, reported, "{object}: {unused:?}");
        }
    }

    #[test]
    fn a_call_counts_for_a_keyword_name_and_in_brackets() {
        for call in [
            "Code();",
            "Total := Code();",
            "Total := Retain[Code()];",
            "Total := Retain[1 + Retain[Code()]];",
            "if Total in [1, Code()] then;",
            "if Total in [this.Code()] then;",
        ] {
            for name in ["Code", "Index"] {
                let call = call.replace("Code", name);
                let text = format!("codeunit 50100 Lib\n{{\n    trigger OnRun()\n    var\n        Retain: array[9] of Integer;\n        Total: Integer;\n    begin\n        {call}\n    end;\n\n    local procedure {name}(): Integer\n    begin\n    end;\n}}\n");
                let unused =
                    dead_code(&workspace_with_files(vec![("/src/Lib.al", &text)])).unwrap();
                assert!(!flagged(&unused, name), "{call}: {unused:?}");
            }
        }
    }

    #[test]
    fn a_truly_unused_local_procedure_is_still_high_confidence() {
        let ws = workspace_with_files(vec![(
            "/src/Lib.al",
            r#"codeunit 50100 "Lib"
{
    local procedure NeverCalled()
    begin
    end;
}"#,
        )]);
        let unused = dead_code(&ws).unwrap();
        assert!(
            unused
                .iter()
                .any(|u| u.name == "NeverCalled" && u.confidence == Confidence::High),
            "{unused:?}"
        );
    }

    #[test]
    fn a_call_in_another_letter_case_outside_ascii_counts() {
        let ws = workspace_with_files(vec![(
            "/src/Lib.al",
            r#"codeunit 50100 "Lib"
{
    trigger OnRun()
    begin
        "über"();
        ÉTÉ();
        "wi"();
    end;

    local procedure "Über"()
    begin
    end;

    local procedure Été()
    begin
    end;

    local procedure "Wİ"()
    begin
    end;
}"#,
        )]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "Über") && !flagged(&unused, "Été"));
        // `İ` is not `i`, so nothing calls this one.
        assert!(flagged(&unused, "Wİ"), "{unused:?}");
    }

    #[test]
    fn a_call_in_a_page_field_expression_counts() {
        let ws = workspace_with_files(vec![
            (
                "/src/Lib.al",
                r#"codeunit 50100 "Lib"
{
    procedure CalcIt(Value: Decimal): Decimal
    begin
    end;
}"#,
            ),
            (
                "/src/Pg.al",
                r#"page 50101 "Pg"
{
    SourceTable = Customer;
    layout
    {
        area(Content)
        {
            field(Cost; Lib.CalcIt(GetCost()))
            {
                ApplicationArea = All;
            }
        }
    }

    local procedure GetCost(): Decimal
    begin
    end;
}"#,
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "GetCost"), "{unused:?}");
        assert!(!flagged(&unused, "CalcIt"), "{unused:?}");
    }

    #[test]
    fn a_call_through_a_global_variable_in_a_page_field_expression_counts() {
        let ws = workspace_with_files(vec![
            (
                "/src/a.al",
                "codeunit 50100 \"Lib\"\n{\n    procedure GetDocumentProfit(): Decimal\n    begin\n    end;\n}\n",
            ),
            (
                "/src/p.al",
                "page 50101 \"Pg\"\n{\n    layout\n    {\n        area(Content)\n        {\n            field(\"AUK HdrProfitPct\"; ProfitCalcMngt.GetDocumentProfit())\n            {\n            }\n        }\n    }\n    var\n        ProfitCalcMngt: Codeunit Lib;\n}\n",
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "GetDocumentProfit"), "{unused:?}");
    }

    #[test]
    fn a_call_in_a_report_column_expression_counts() {
        let ws = workspace_with_files(vec![
            (
                "/src/Lib.al",
                r#"codeunit 50100 "Lib"
{
    procedure ForLine(Value: Integer): Text
    begin
    end;
}"#,
            ),
            (
                "/src/Rep.al",
                r#"reportextension 50101 "Rep Ext" extends "Some Report"
{
    dataset
    {
        add(Line)
        {
            column(Qty; Format(GetQty(Line, 1)) + Lib.ForLine(2))
            {
            }
        }
    }

    local procedure GetQty(Value: Integer; Kind: Integer): Decimal
    begin
    end;
}"#,
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "GetQty"), "{unused:?}");
        assert!(!flagged(&unused, "ForLine"), "{unused:?}");
    }

    #[test]
    fn an_interface_implementation_is_not_dead() {
        let ws = workspace_with_files(vec![
            (
                "/src/IShip.al",
                r#"interface IShip
{
    procedure Book(Id: Integer);
    procedure Cancel(Id: Integer);
}"#,
            ),
            (
                "/src/Carrier.al",
                r#"codeunit 50100 "Carrier" implements IShip
{
    procedure Book(Id: Integer)
    begin
    end;

    procedure Cancel(Id: Integer)
    begin
    end;

    procedure Unrelated()
    begin
    end;
}"#,
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "Book"), "{unused:?}");
        assert!(!flagged(&unused, "Cancel"), "{unused:?}");
        assert!(flagged(&unused, "Unrelated"), "{unused:?}");
    }

    #[test]
    fn a_local_procedure_is_not_kept_alive_by_a_call_in_another_object() {
        let ws = workspace_with_files(vec![
            (
                "/src/A.al",
                "codeunit 50100 \"A\"\n{\n    local procedure Encode(Input: Text): Text\n    begin\n    end;\n}\n",
            ),
            (
                "/src/B.al",
                "codeunit 50101 \"B\"\n{\n    procedure Run()\n    begin\n        Encode('x');\n    end;\n\n    local procedure Encode(Input: Text): Text\n    begin\n    end;\n}\n",
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        let hits: Vec<_> = unused
            .iter()
            .filter(|u| u.name == "Encode")
            .map(|u| u.object.as_str())
            .collect();
        assert_eq!(hits, vec!["A"], "{unused:?}");
    }

    #[test]
    fn a_field_named_in_a_key_is_not_unused() {
        let ws = workspace_with_files(vec![(
            "/src/Setup.al",
            r#"table 50100 "Setup"
{
    fields
    {
        field(1; "Primary Key"; Code[10]) { }
        field(2; Orphan; Integer) { }
    }
    keys
    {
        key(PK; "Primary Key") { Clustered = true; }
    }
}"#,
        )]);
        let unused = dead_code(&ws).unwrap();
        assert!(!flagged(&unused, "Primary Key"), "{unused:?}");
        assert!(flagged(&unused, "Orphan"), "{unused:?}");
    }

    #[test]
    fn event_subscriber_and_test_not_flagged_as_dead() {
        // A local [EventSubscriber] is dispatched by the event system and a
        // [Test] is runner-invoked; neither has a direct call site, but neither
        // must be reported as dead code. A genuinely-unused plain helper
        // in the same object still must be.
        let ws = workspace_with_files(vec![
            (
                "/src/Pub.al",
                r#"codeunit 50101 "Some Pub"
{
    [IntegrationEvent(false, false)]
    procedure OnFoo()
    begin
    end;
}"#,
            ),
            (
                "/src/Subs.al",
                r#"codeunit 50100 "Subs"
{
    Subtype = Test;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Some Pub", 'OnFoo', '', false, false)]
    local procedure HandleFoo()
    begin
    end;

    [Test]
    procedure TestSomething()
    begin
    end;

    [ConfirmHandler]
    procedure HandleConfirm(Question: Text; var Reply: Boolean)
    begin
    end;

    local procedure GenuinelyUnused()
    begin
    end;
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();
        for name in ["HandleFoo", "TestSomething", "HandleConfirm"] {
            assert!(
                !unused.iter().any(|u| u.name == name),
                "{name} is framework-invoked and must not be flagged; got {unused:?}"
            );
        }
        assert!(
            unused.iter().any(|u| u.name == "GenuinelyUnused"),
            "a plain uncalled helper must still be flagged; got {unused:?}"
        );
    }

    #[test]
    fn unused_table_field_detected() {
        let ws = workspace_with_files(vec![
            (
                "/src/MyTable.al",
                r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Name"; Text[100]) { }
        field(3; "Legacy Flag"; Boolean) { }
    }
}"#,
            ),
            (
                "/src/MyPage.al",
                r#"page 50100 "My Page"
{
    SourceTable = "My Table";
    layout
    {
        area(Content)
        {
            field("No."; Rec."No.") { }
            field("Name"; Rec."Name") { }
        }
    }
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            unused.iter().any(|u| u.name == "Legacy Flag"
                && u.kind == UnusedKind::Field
                && u.reason == UnusedReason::ZeroReferences),
            "Expected 'Legacy Flag' field to be flagged. Got: {:?}",
            unused
        );

        assert!(
            !unused
                .iter()
                .any(|u| u.name == "No." && u.kind == UnusedKind::Field),
            "'No.' should not be flagged as unused"
        );
        assert!(
            !unused
                .iter()
                .any(|u| u.name == "Name" && u.kind == UnusedKind::Field),
            "'Name' should not be flagged as unused"
        );
    }

    #[test]
    fn collect_fields_uses_ast_and_ignores_comments() {
        let text = r#"table 50100 "T"
{
    fields {
        field(
            1;
            "Real";
            Integer)
        { }
        /*
        field(2; "Phantom"; Integer) { }
        */
        /* old: field(99; "Removed"; Integer) */ field(3; "AlsoReal"; Integer) { }
    }
}"#;
        let mut parser = al_syntax::AlParser::new();
        let parsed = parser.parse(text);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let fields = collect_table_fields(parsed.tree.root_node(), text);
        let names: Vec<_> = fields.iter().map(|(n, ..)| n.as_str()).collect();
        assert_eq!(names, vec!["Real", "AlsoReal"]);
    }

    #[test]
    fn orphaned_subscriber_detected() {
        let ws = project_with_files(vec![(
            "/src/MySub.al",
            r#"codeunit 50102 "My Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Old Publisher", 'OnOldEvent', '', false, false)]
    local procedure HandleOldEvent()
    begin
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            unused.iter().any(|u| u.name == "HandleOldEvent"
                && u.kind == UnusedKind::Subscriber
                && u.reason == UnusedReason::PublisherRemoved),
            "Expected orphaned subscriber to be detected. Got: {:?}",
            unused
        );
    }

    #[test]
    fn no_false_positives_for_local_calls() {
        let ws = workspace_with_files(vec![(
            "/src/Internal.al",
            r#"codeunit 50103 "Internal"
{
    procedure PublicEntry()
    begin
        InternalHelper();
    end;

    local procedure InternalHelper()
    begin
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            !unused.iter().any(|u| u.name == "InternalHelper"),
            "InternalHelper is called locally, should not be flagged"
        );
    }

    #[test]
    fn empty_workspace_returns_empty() {
        let ws = Workspace::new();
        let unused = dead_code(&ws).unwrap();
        assert!(unused.is_empty());
    }

    #[test]
    fn event_publishers_not_flagged_as_unused_procedures() {
        let ws = workspace_with_files(vec![(
            "/src/Publisher.al",
            r#"codeunit 50104 "My Publisher"
{
    [IntegrationEvent(false, false)]
    local procedure OnAfterPost(var SalesHeader: Record "Sales Header")
    begin
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            !unused.iter().any(|u| u.name == "OnAfterPost"),
            "Event publishers should not be flagged as dead code"
        );
    }

    #[test]
    fn procedure_named_name_not_masked_by_field_access() {
        let ws = workspace_with_files(vec![
            (
                "/src/MyCodeunit.al",
                r#"codeunit 50200 "My Codeunit"
{
    local procedure Name()
    begin
    end;
}"#,
            ),
            (
                "/src/Caller.al",
                r#"page 50200 "My Page"
{
    SourceTable = "My Table";
    layout
    {
        area(Content)
        {
            field(NameField; Rec.Name) { }
            field(NameField2; Rec2.Name) { }
        }
    }
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            unused
                .iter()
                .any(|u| u.name == "Name" && u.kind == UnusedKind::Procedure),
            "Procedure 'Name' must be flagged as unused despite Rec.Name field accesses. Got: {:?}",
            unused
        );
    }

    #[test]
    fn dead_code_procedure_in_string_literal_does_not_count_as_call() {
        let ws = workspace_with_files(vec![
            (
                "/src/Definer.al",
                r#"codeunit 50300 "Definer"
{
    procedure DoStuff()
    begin
    end;
}"#,
            ),
            (
                "/src/Other.al",
                r#"codeunit 50301 "Other"
{
    procedure Run()
    var
        msg: Text;
    begin
        msg := 'DoStuff(';
    end;
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();
        assert!(
            unused
                .iter()
                .any(|u| u.name == "DoStuff" && u.kind == UnusedKind::Procedure),
            "DoStuff is referenced ONLY inside a string literal — must still be reported as unused. \
             Got: {:?}",
            unused
        );
    }

    #[test]
    fn unused_field_detected_despite_bare_identifier_in_other_files() {
        let ws = workspace_with_files(vec![
            (
                "/src/MyTable.al",
                r#"table 50300 "My Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Description"; Text[100]) { }
    }
}"#,
            ),
            (
                "/src/Caller.al",
                r#"codeunit 50301 "Caller"
{
    procedure DoIt()
    var
        Description: Text[100];
    begin
        Description := 'hello';
        Message(Description);
    end;
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();
        assert!(
            unused.iter().any(|u| u.name == "Description"
                && u.kind == UnusedKind::Field
                && u.object == "My Table"),
            "Field 'Description' must be flagged as unused when only a bare identifier appears elsewhere. Got: {:?}",
            unused
        );
    }

    #[test]
    fn unqualified_field_reference_in_own_table_counts_as_use() {
        let ws = workspace_with_files(vec![(
            "/src/MyTable.al",
            r#"table 50302 "My Table"
{
    fields
    {
        field(1; Amount; Decimal) { }
        field(2; Unused; Decimal) { }
    }

    procedure SetAmount()
    begin
        Amount := 1;
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();
        assert!(
            !unused
                .iter()
                .any(|item| item.kind == UnusedKind::Field && item.name == "Amount"),
            "own-table bare field reference must count as use: {unused:?}"
        );
        assert!(
            unused
                .iter()
                .any(|item| item.kind == UnusedKind::Field && item.name == "Unused"),
            "unreferenced field must still be found: {unused:?}"
        );
    }

    #[test]
    fn action_trigger_call_is_found_by_the_ast() {
        let ws = workspace_with_files(vec![(
            "/src/MyPage.al",
            r#"page 50303 "My Page"
{
    actions
    {
        area(Processing)
        {
            action(Run)
            {
                trigger OnAction()
                begin
                    Helper();
                end;
            }
        }
    }

    local procedure Helper()
    begin
    end;
}"#,
        )]);

        let unused = dead_code(&ws).unwrap();
        assert!(
            !unused
                .iter()
                .any(|item| item.kind == UnusedKind::Procedure && item.name == "Helper"),
            "action trigger call must keep Helper live: {unused:?}"
        );
    }

    #[test]
    fn dead_code_does_not_skip_real_call_when_other_procedure_name_contains_target() {
        let ws = workspace_with_files(vec![
            (
                "/src/Target.al",
                r#"codeunit 50300 "Target"
{
    procedure Post()
    begin
    end;
}"#,
            ),
            (
                "/src/Caller.al",
                r#"codeunit 50301 "Caller"
{
    procedure PostDocument()
    var
        target: Codeunit "Target";
    begin
        target.Post();
    end;
}"#,
            ),
        ]);

        let unused = dead_code(&ws).unwrap();

        assert!(
            !unused
                .iter()
                .any(|u| u.name == "Post" && u.kind == UnusedKind::Procedure),
            "Procedure 'Post' is called from another file; must NOT be flagged unused. Got: {:?}",
            unused
        );
    }

    #[test]
    fn subscriber_comments_and_quoted_commas_are_part_of_the_correct_argument() {
        let ws = project_with_files(vec![
            (
                "/src/Hub.al",
                r#"namespace Harvest.Service;
codeunit 50100 "Fruit, Veg" {
    [NonDebuggable]
    [IntegrationEvent(false, false)]
    local procedure "On It's, Time"() begin end;
}"#,
            ),
            (
                "/src/S.al",
                r#"namespace Harvest.Service;
codeunit 50101 Listeners {
    [EventSubscriber(ObjectType::Codeunit, // old ID, name
        Codeunit::Harvest.Service./* x, y */ "Fruit, Veg", 'On It''s, Time', '', false, false)]
    local procedure Qualified() begin end;

    [EventSubscriber(ObjectType:: /* a, b */ Codeunit, 50100 /* alias, note */, 'On It''s, Time', '', false, false)]
    local procedure ById() begin end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Fruit, Veg", 'On It''s, Time', '', false, false)]
    local procedure Named() begin end;
}"#,
            ),
        ]);
        assert_eq!(subscribers(&ws), vec![]);
    }

    #[test]
    fn subscriber_after_another_attribute_still_reports_a_missing_event() {
        let ws = project_with_files(vec![
            (
                "/src/Hub.al",
                r#"codeunit 50100 Produce {
    [Obsolete('Now use [IntegrationEvent] on another method', '1.0')]
    local procedure Retired() begin end;
}"#,
            ),
            (
                "/src/S.al",
                r#"codeunit 50101 Listeners {
    [NonDebuggable]
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Produce, 'Retired', '', false, false)]
    local procedure OnOldEvent() begin end;

    [Obsolete('A note about [EventSubscriber] in documentation', '1.0')]
    local procedure Spare() begin end;
}"#,
            ),
        ]);
        let rows = subscribers(&ws);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "OnOldEvent");
        assert_eq!(rows[0].1, UnusedReason::EventRemoved);
        let unused = dead_code(&ws).unwrap();
        for name in ["Retired", "Spare"] {
            assert!(
                unused
                    .iter()
                    .any(|row| row.name == name && row.kind == UnusedKind::Procedure),
                "{unused:?}"
            );
        }
    }

    #[test]
    fn subscriber_object_ids_never_alias_quoted_numbers() {
        let ws = project_with_files(vec![
            (
                "/src/Targets.al",
                r#"codeunit 50112 "50113" {
    [IntegrationEvent(false, false)]
    local procedure OnNamed() begin end;
}
codeunit 50113 Dispatcher {
    [IntegrationEvent(false, false)]
    local procedure OnNumbered() begin end;
}
codeunit 50114 "50115" {
    [IntegrationEvent(false, false)]
    local procedure OnNamed() begin end;
}"#,
            ),
            (
                "/src/S.al",
                r#"codeunit 50101 Listeners {
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"50113", 'OnNamed', '', false, false)]
    local procedure ByName() begin end;

    [EventSubscriber(ObjectType::Codeunit, 50113, 'OnNumbered', '', false, false)]
    local procedure ById() begin end;

    [EventSubscriber(ObjectType::Codeunit, 50115, 'OnNamed', '', false, false)]
    local procedure MissingById() begin end;
}"#,
            ),
        ]);
        assert_eq!(
            subscribers(&ws),
            vec![(
                "MissingById".to_owned(),
                UnusedReason::PublisherRemoved,
                Confidence::High,
                None
            )]
        );
    }

    #[test]
    fn subscriber_checks_the_current_source_before_cached_workspace_symbols() {
        let ws = project_with_files(vec![(
            "/src/Objects.al",
            r#"codeunit 50100 Produce {
    [IntegrationEvent(false, false)]
    local procedure OnNew() begin end;
}
codeunit 50101 Listeners {
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnNew', '', false, false)]
    local procedure Valid() begin end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Produce, 'OnOld', '', false, false)]
    local procedure Stale() begin end;
}"#,
        )]);
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Codeunit,
            id: 50100,
            name: "Produce".into(),
            package: "workspace".into(),
            methods: vec![al_symbols::MethodSymbol {
                name: "OnOld".into(),
                is_local: true,
                is_internal: false,
                is_protected: false,
                parameters: vec![],
                return_type: None,
                attributes: vec![al_symbols::AttributeSymbol {
                    name: "IntegrationEvent".into(),
                    arguments: vec![],
                }],
            }],
            ..Default::default()
        }]);
        let findings = subscribers(&ws);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].0, "Stale");
        assert_eq!(findings[0].1, UnusedReason::EventRemoved);
    }

    /// `ObjectType::Codeunit, 50100` names the publisher by ID, as AL allows
    /// and every package subscriber does. Looking `50100` up as a name called
    /// the subscriber orphaned, with high confidence, and told the user to
    /// delete live code.
    #[test]
    fn a_subscriber_naming_its_publisher_by_id_is_not_orphaned() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/Publisher.al"),
            r#"codeunit 50100 "Sales Publisher"
{
    [IntegrationEvent(false, false)]
    local procedure OnAfterPost()
    begin
    end;
}"#
            .to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/Subscriber.al"),
            r#"codeunit 50101 "Sales Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPost', '', false, false)]
    local procedure ByNumericId()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, 50199, 'OnAfterPost', '', false, false)]
    local procedure ToAMissingId()
    begin
    end;
}"#
            .to_string(),
        );

        let results = dead_code(&ws).unwrap();
        let orphans: Vec<_> = results
            .iter()
            .filter(|r| r.kind == UnusedKind::Subscriber)
            .map(|r| r.name.as_str())
            .collect();

        assert!(!orphans.contains(&"ByNumericId"), "{orphans:?}");
        assert!(orphans.contains(&"ToAMissingId"), "{orphans:?}");
    }

    /// `_target_event` was bound but never used, so a subscriber to a removed
    /// or renamed event on a still-existing publisher was never reported.
    #[test]
    fn orphaned_subscriber_to_a_removed_event_is_reported() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/Publisher.al"),
            r#"codeunit 50100 "Sales Publisher"
{
    [IntegrationEvent(false, false)]
    local procedure OnAfterPost()
    begin
    end;
}"#
            .to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/Subscriber.al"),
            r#"codeunit 50101 "Sales Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales Publisher", 'OnBeforePost', '', false, false)]
    local procedure HandleBeforePost()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales Publisher", 'OnAfterPost', '', false, false)]
    local procedure HandleAfterPost()
    begin
    end;
}"#
            .to_string(),
        );

        let results = dead_code(&ws).unwrap();
        let orphans: Vec<_> = results
            .iter()
            .filter(|r| r.kind == UnusedKind::Subscriber)
            .collect();
        assert!(
            orphans
                .iter()
                .any(|r| r.name == "HandleBeforePost" && r.reason == UnusedReason::EventRemoved),
            "subscriber to the removed 'OnBeforePost' must be reported: {orphans:?}"
        );
        assert!(
            !orphans.iter().any(|r| r.name == "HandleAfterPost"),
            "subscriber to a live event must not be reported: {orphans:?}"
        );
    }

    /// Table/page platform events are declared nowhere, so they must never be
    /// reported as removed.
    #[test]
    fn platform_table_events_are_not_reported_as_removed() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/MyTable.al"),
            r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[50])
        {
            DataClassification = CustomerContent;
        }
    }
}"#
            .to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/src/TableSubscriber.al"),
            r#"codeunit 50101 "Table Subscriber"
{
    [EventSubscriber(ObjectType::Table, Database::"My Table", 'OnAfterInsertEvent', '', false, false)]
    local procedure HandleInsert()
    begin
    end;
}"#
            .to_string(),
        );

        let results = dead_code(&ws).unwrap();
        assert!(
            !results
                .iter()
                .any(|r| r.kind == UnusedKind::Subscriber && r.name == "HandleInsert"),
            "platform table events must not be flagged: {results:?}"
        );
    }

    const REFLECTIVE_TABLE: &str = r#"table 50100 "Service Table"
{
    fields
    {
        field(1; "Code"; Code[20]) { }
        field(2; "Description"; Text[100]) { }
    }
}"#;

    const PLAIN_TABLE: &str = r#"table 50101 "Plain Table"
{
    fields
    {
        field(1; "Code"; Code[20]) { }
        field(2; "Legacy"; Text[100]) { }
    }
}"#;

    fn field_finding<'a>(
        unused: &'a [UnusedSymbol],
        object: &str,
        name: &str,
    ) -> Option<&'a UnusedSymbol> {
        unused
            .iter()
            .find(|u| u.kind == UnusedKind::Field && u.object == object && u.name == name)
    }

    fn assert_reflective(codeunit: &str) {
        let ws = workspace_with_files(vec![
            ("/src/Service.al", REFLECTIVE_TABLE),
            ("/src/Plain.al", PLAIN_TABLE),
            ("/src/Cu.al", codeunit),
        ]);
        let unused = dead_code(&ws).unwrap();
        let hit = field_finding(&unused, "Service Table", "Description")
            .unwrap_or_else(|| panic!("Description must still be listed: {unused:?}"));
        assert_eq!(hit.confidence, Confidence::Low, "{hit:?}");
        assert_eq!(hit.reason, UnusedReason::ReflectiveAccess, "{hit:?}");
        let other = field_finding(&unused, "Plain Table", "Legacy")
            .unwrap_or_else(|| panic!("Legacy must still be listed: {unused:?}"));
        assert_eq!(other.confidence, Confidence::Medium, "{other:?}");
        assert_eq!(other.reason, UnusedReason::ZeroReferences, "{other:?}");
    }

    #[test]
    fn a_field_of_a_table_opened_by_database_name_is_reflective_access() {
        assert_reflective(
            r#"codeunit 50100 "Fill"
{
    procedure Run()
    var
        RecRef: RecordRef;
    begin
        RecRef.Open(Database::"Service Table");
        RecRef.Field(1).Value := 'A';
    end;
}"#,
        );
    }

    #[test]
    fn a_field_of_a_table_opened_by_number_is_reflective_access() {
        assert_reflective(
            r#"codeunit 50100 "Fill"
{
    procedure Run()
    var
        RecRef: RecordRef;
    begin
        RecRef.Open(50100);
        RecRef.Field(2).Value := 'A';
    end;
}"#,
        );
    }

    #[test]
    fn a_field_of_a_table_passed_to_get_table_is_reflective_access() {
        assert_reflective(
            r#"codeunit 50100 "Fill"
{
    var
        Service: Record "Service Table";

    procedure Run()
    var
        RecRef: RecordRef;
    begin
        RecRef.GetTable(Service);
        RecRef.SetTable(Service);
    end;
}"#,
        );
    }

    #[test]
    fn a_record_ref_opened_from_a_variable_downgrades_no_table() {
        let ws = workspace_with_files(vec![
            ("/src/Service.al", REFLECTIVE_TABLE),
            (
                "/src/Cu.al",
                r#"codeunit 50100 "Fill"
{
    procedure Run(TableNo: Integer)
    var
        RecRef: RecordRef;
    begin
        RecRef.Open(TableNo);
    end;
}"#,
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        let hit = field_finding(&unused, "Service Table", "Description").unwrap();
        assert_eq!(hit.confidence, Confidence::Medium, "{hit:?}");
    }

    #[test]
    fn a_name_in_a_comment_or_string_does_not_count_as_record_ref_access() {
        let ws = workspace_with_files(vec![
            ("/src/Service.al", REFLECTIVE_TABLE),
            (
                "/src/Cu.al",
                r#"codeunit 50100 "Fill"
{
    procedure Run()
    var
        Text: Text;
    begin
        // RecRef.Open(Database::"Service Table");
        Text := 'RecRef.Open(50100)';
    end;
}"#,
            ),
        ]);
        let unused = dead_code(&ws).unwrap();
        let hit = field_finding(&unused, "Service Table", "Description").unwrap();
        assert_eq!(hit.confidence, Confidence::Medium, "{hit:?}");
    }
}
