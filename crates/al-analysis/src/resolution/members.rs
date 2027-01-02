//! Resolving an expression to a type, and a member on that type.
//!
//! A member can come from workspace source, from a composed symbol-package
//! object (base plus its extensions), from the platform-owned system fields
//! every `Record` carries, or from the CodeAnalysis builtin catalog. The order
//! below is the order those sources are consulted.

use al_syntax::binding::{self, RecordScope};
use al_syntax::IdentifierText;
use std::borrow::Cow;
use tree_sitter::Tree;
use url::Url;

use al_workspace::{Workspace, WorkspaceStateError};

use crate::queries::Position;

use super::calls::ProcedureLookup;
use super::type_text::{
    collection_arguments, format_builtin_signature, format_method_signature, parse_type_expr,
    split_last, strip_length,
};
use super::workspace_objects::{
    page_source_table, receiver_targets, workspace_extension_member, workspace_member,
    workspace_object_type, ObjectTarget,
};
use super::xml_doc::format_xml_doc;
use super::{ResolvedMember, ResolvedMemberKind, ResolvedType};

/// Look up the CodeAnalysis member catalog that belongs to `receiver`.
///
/// The bridge exposes AL value types (for example `JsonObject`) separately
/// from their member-bearing compiler classes (`JsonObjectClass`). Object
/// instances use a handful of non-mechanical class names. Resolving that alias
/// here keeps hover, completion, and signature help receiver-aware; searching
/// the entire catalog by method name can silently select an unrelated owner
/// when several types expose the same method.
pub(crate) fn builtin_for<'a>(
    cache: &'a al_semantic::SemanticCache,
    receiver: &ResolvedType,
) -> Option<&'a al_semantic::BuiltinType> {
    // `Text[100]` names the same type as `Text`; the catalog is keyed by the
    // bare name, so the length qualifier is dropped for the lookup while the
    // declared spelling stays on the ResolvedType for display.
    let type_name = collection_arguments(&receiver.type_name)
        .map_or_else(|| strip_length(&receiver.type_name), |(name, _, _)| name);
    let member_class = match type_name.to_ascii_lowercase().as_str() {
        "record" => Some("TableClass".to_string()),
        "codeunit" if receiver.type_subtype.is_some() => Some("CodeunitInstanceClass".to_string()),
        "report" if receiver.type_subtype.is_some() => Some("ReportInstanceClass".to_string()),
        "xmlport" if receiver.type_subtype.is_some() => Some("XmlportInstanceClass".to_string()),
        "query" if receiver.type_subtype.is_some() => Some("QueryInstanceClass".to_string()),
        _ => Some(format!("{type_name}Class")),
    };

    member_class
        .as_deref()
        .and_then(|name| cache.get_type(name))
        .or_else(|| cache.get_type(type_name))
        .or_else(|| {
            receiver
                .type_subtype
                .as_deref()
                .and_then(|subtype| cache.get_type(subtype))
        })
}

/// Return members valid on this receiver. A bare built-in class name and a
/// variable of its value type have different methods (e.g. Text.CopyStr vs
/// MyText.Contains). Clone only for generic and receiver-specific signatures.
pub(crate) fn builtin_methods<'a>(
    workspace: &Workspace,
    uri: Option<&Url>,
    builtin: &'a al_semantic::BuiltinType,
    receiver: &'a ResolvedType,
) -> impl Iterator<Item = Cow<'a, al_semantic::BuiltinMethod>> + 'a {
    use super::workspace_objects::{table_binding, TableBinding};
    let target = uri
        .map(|uri| super::target_for(workspace, uri))
        .unwrap_or_default();
    let static_access = receiver.type_name.ends_with("Class");
    let arguments = collection_arguments(&receiver.type_name);
    // Microsoft's CodeunitInstanceClass catalog has a single Run(var
    // Record: Table) template. The compiler substitutes the TableNo
    // record, or drops the parameter entirely on an unbound codeunit.
    let run = receiver
        .type_subtype
        .as_deref()
        .filter(|_| builtin.name == "CodeunitInstanceClass" && !static_access)
        .and_then(|name| table_binding(workspace, uri, name, "Codeunit", "TableNo"));
    builtin
        .methods
        .iter()
        .filter(move |method| method.is_static == static_access && method.available_in(target))
        .map(move |method| {
            if let Some(binding) = run.as_ref().filter(|_| method.name.is_identifier("Run")) {
                let mut method = method.clone();
                match binding {
                    TableBinding::Absent => method.parameters.clear(),
                    TableBinding::Named(name) => {
                        if let Some(record) = method.parameters.first_mut() {
                            record.type_name =
                                super::type_text::format_type_detail("Record", Some(name));
                        }
                    }
                }
                return Cow::Owned(method);
            }
            let Some((_, first, second)) = arguments else {
                return Cow::Borrowed(method);
            };
            let substitute = |ty: &mut String| {
                let arg = |name: &str| match name {
                    "T" | "TKey" => Some(first),
                    "TValue" => second,
                    _ => None,
                };
                if let Some(replacement) = arg(ty) {
                    *ty = replacement.into();
                } else if let Some((_, element, None)) = collection_arguments(ty) {
                    if let Some(replacement) = arg(element) {
                        *ty = format!("List of [{replacement}]");
                    }
                }
            };
            let mut method = method.clone();
            for parameter in &mut method.parameters {
                substitute(&mut parameter.type_name);
            }
            if let Some(result) = &mut method.return_type {
                substitute(result);
            }
            Cow::Owned(method)
        })
}

pub(crate) fn resolve_expression_type(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &Tree,
    expr: &str,
    position: Position,
) -> Result<Option<ResolvedType>, WorkspaceStateError> {
    let resolver = al_syntax::TypeResolver::new(tree, text);
    resolve_receiver(workspace, uri, &resolver, expr, position)
}

/// Reuse scope and line indexes across member lookups in one file snapshot.
pub(crate) fn resolve_receiver(
    workspace: &Workspace,
    uri: &Url,
    resolver: &al_syntax::TypeResolver<'_>,
    expr: &str,
    position: Position,
) -> Result<Option<ResolvedType>, WorkspaceStateError> {
    let expr = expr.trim();
    if expr.is_empty() {
        tracing::debug!("resolve_type: empty expression");
        return Ok(None);
    }

    if let Some((lhs, rhs)) = split_last(expr, "::") {
        // Enum::"Payment State" names the declared type, even when a
        // system option or a local variable has the same display name.
        if lhs.eq_ignore_ascii_case("enum") && !rhs.is_empty() {
            return Ok(Some(parse_type_expr(&format!("Enum {rhs}"))));
        }
        tracing::debug!(expr = %expr, lhs = %lhs, "resolve_type: scope split, recursing on lhs");
        return resolve_receiver(workspace, uri, resolver, lhs, position);
    }

    if let Some((lhs, rhs)) = split_last(expr, ".") {
        tracing::debug!(expr = %expr, lhs = %lhs, rhs = %rhs, "resolve_type: dot split, resolving receiver then member");
        let Some(receiver) = resolve_receiver(workspace, uri, resolver, lhs, position)? else {
            return Ok(None);
        };
        // A call step (`AsValue()`) resolves by its name to its return type.
        let rhs = rhs.split_once('(').map_or(rhs, |(name, _)| name).trim();
        let result = resolve_member(workspace, uri, &receiver, &rhs.unquote_identifier())?
            .and_then(|member| member.type_info);
        tracing::debug!(
            expr = %expr,
            result = ?result.as_ref().map(|r| format!("{}({})", r.type_name, r.type_subtype.as_deref().unwrap_or(""))),
            "resolve_type: dot chain result"
        );
        return Ok(result);
    }

    // Access paths retain the source spelling. TypeResolver compares the
    // decoded AL names, including any doubled quotes inside the receiver.
    let explicitly_quoted = expr.starts_with('"');
    let decoded = expr.unquote_identifier();
    let expr = decoded.as_ref();
    if let Some(decl) = resolver.resolve_type(expr, position.into()) {
        tracing::debug!(
            expr = %expr,
            type_name = %decl.type_name,
            type_subtype = ?decl.type_subtype,
            "resolve_type: found via TypeResolver"
        );
        use al_syntax::type_resolver::VariableScope;
        let mut subtype = decl.type_subtype;
        // receiver_targets also accepts decoded names from older indexes.
        // Keep the parser's qualification here, before that fallback can
        // confuse a namespace separator with a literal identifier dot.
        if let Some(raw) = subtype.as_deref().filter(|s| s.contains('.')).filter(|_| {
            decl.type_name.is_identifier("Record")
                || decl.type_name.is_identifier("Codeunit")
                || decl.type_name.is_identifier("Enum")
        }) {
            let page_source = decl.scope == VariableScope::TriggerImplicit
                && resolver
                    .node_at(position.into())
                    .and_then(|node| {
                        binding::ancestors(node).find(|n| n.kind() == "object_declaration")
                    })
                    .and_then(|obj| obj.child_by_field_name("kind"))
                    .is_some_and(|kind| kind.kind() == "kw_page");
            if decl.subtype_is_qualified || page_source {
                subtype = Some(super::type_text::source_object_name(raw));
            } else if !matches!(
                decl.scope,
                VariableScope::TriggerImplicit | VariableScope::SelfImplicit
            ) {
                subtype = Some(format!(
                    r#""{}""#,
                    al_project::scaffold::al_escape_name(raw)
                ));
            }
        }
        return Ok(Some(ResolvedType {
            type_name: decl.type_name,
            type_subtype: subtype,
        }));
    }

    // Rec in a page extension depends on another object. It still exists
    // when the app requires explicit qualification of all record members.
    if (expr.is_identifier("Rec") || expr.is_identifier("xRec")) && !explicitly_quoted {
        if let Some(node) = resolver.node_at(position.into()) {
            for scope in resolver.implicit_records(node) {
                if let RecordScope::SourceTableOf(page) = scope {
                    return Ok(page_source_table(workspace, uri, &page).map(record_type));
                }
            }
        }
    }

    if let Some(path) = workspace.file_index.object_path(expr) {
        tracing::debug!(expr = %expr, path = %path.display(), "resolve_type: found in workspace_objects");
        return Ok(workspace_object_type(workspace, &path));
    }

    let result = workspace
        .symbols
        .find_by_name(expr)
        .map(|entry| ResolvedType {
            type_name: entry.kind.to_string(),
            type_subtype: Some(entry.name.clone()),
        });
    // An unqualified system class or option wins over an unrelated object
    // from a dependency. In particular, BC ships a table named Session and
    // an application enum named Action. Local variables still win above and
    // a quoted object name or a declared subtype remains explicit.
    if result.is_none() || !explicitly_quoted {
        let cache = workspace
            .semantic_cache
            .read()
            .map_err(|_| WorkspaceStateError::Poisoned {
                component: "semantic_cache",
            })?;
        if let Some(builtin) = cache
            .get_type(&format!("{expr}Class"))
            .or_else(|| cache.get_type(expr))
            .filter(|ty| {
                result.is_none()
                    || !ty.enum_values.is_empty()
                    || ty.methods.iter().any(|m| m.is_static)
            })
        {
            tracing::debug!(
                expr = %expr,
                builtin_type = %builtin.name,
                "resolve_type: found built-in type or static class"
            );
            return Ok(Some(ResolvedType {
                type_name: builtin.name.clone(),
                type_subtype: None,
            }));
        }
    }

    match &result {
        Some(resolved) => tracing::debug!(
            expr = %expr,
            type_name = %resolved.type_name,
            type_subtype = ?resolved.type_subtype,
            "resolve_type: found in symbol index"
        ),
        None => tracing::debug!(expr = %expr, "resolve_type: no match found"),
    }
    Ok(result)
}

/// A caller's view borrows members from the symbol index. Avoid cloning
/// every string and parameter of a table to read one field or signature.
pub(crate) struct ComposedMembers<'a> {
    object: std::sync::Arc<al_symbols::ComposedObject>,
    access: super::visibility::PackageAccess<'a>,
}

impl ComposedMembers<'_> {
    pub(crate) fn methods(&self) -> impl Iterator<Item = &al_symbols::MethodSymbol> {
        self.object
            .all_methods
            .iter()
            .enumerate()
            .filter_map(|(index, method)| {
                self.access
                    .method(&self.object, index, method)
                    .then_some(method)
            })
    }

    pub(super) fn fields(&self) -> impl Iterator<Item = &al_symbols::FieldSymbol> {
        self.object
            .all_fields
            .iter()
            .filter(|field| self.access.field(&self.object, field))
    }

    pub(super) fn enum_values(&self) -> &[al_symbols::EnumValueSymbol] {
        &self.object.all_enum_values
    }
}

/// A table and a page often have the same name. AL resolves a method
/// against the declared type, even when another package was indexed first.
pub(crate) fn package_object_matches(kind: al_symbols::ObjectKind, al_type: &str) -> bool {
    let expected = match al_type.to_ascii_lowercase().as_str() {
        "testpage" => "Page",
        "testrequestpage" => "Report",
        _ => al_type,
    };
    kind.al_keyword().eq_ignore_ascii_case(expected)
        || al_syntax::object_kind_to_al_type(kind.al_keyword()).eq_ignore_ascii_case(expected)
}

/// Look up an already decoded object name. Dots here are literal, including
/// when the type syntax supplied a separate namespace.
pub(super) fn packages_named(
    workspace: &Workspace,
    name: &str,
    al_type: &str,
) -> Vec<std::sync::Arc<al_symbols::SymbolEntry>> {
    use al_symbols::source_availability::is_workspace_package;
    let mut entries = workspace.symbols.get_by_name(name);
    // The package index can contain stale workspace objects. Read those
    // from the live file index, including unsaved declarations.
    entries.retain(|entry| {
        !is_workspace_package(&entry.package) && package_object_matches(entry.kind, al_type)
    });
    entries
}

/// The symbol index keys objects by their own name. A quoted AL name
/// can itself contain dots, so try it intact before interpreting a prefix
/// as a namespace. Never fall back to a different namespace after a miss.
pub(crate) fn package_objects(
    workspace: &Workspace,
    name: &str,
    al_type: &str,
    caller: Option<&Url>,
) -> Vec<std::sync::Arc<al_symbols::SymbolEntry>> {
    package_entries(receiver_targets(workspace, caller, name, al_type)).collect()
}

fn package_entries(
    targets: Vec<ObjectTarget>,
) -> impl Iterator<Item = std::sync::Arc<al_symbols::SymbolEntry>> {
    targets.into_iter().filter_map(|target| match target {
        ObjectTarget::Package(entry) => Some(entry),
        ObjectTarget::Source { .. } => None,
    })
}

/// Members of each visible package type, including its package extensions.
/// Workspace extensions are read from live source to reflect unsaved edits.
pub(crate) fn composed_members_for<'a>(
    workspace: &'a Workspace,
    name: &str,
    al_type: &str,
    caller: Option<(&Url, Position)>,
) -> Vec<ComposedMembers<'a>> {
    let uri = caller.map(|(uri, _)| uri);
    composed_for_targets(
        workspace,
        receiver_targets(workspace, uri, name, al_type),
        al_type,
        uri,
        caller.map(|(_, position)| position),
    )
}

fn composed_for_targets<'a>(
    workspace: &'a Workspace,
    targets: Vec<ObjectTarget>,
    al_type: &str,
    caller: Option<&Url>,
    position: Option<Position>,
) -> Vec<ComposedMembers<'a>> {
    use al_symbols::source_availability::is_workspace_package;
    if !targets
        .iter()
        .any(|target| matches!(target, ObjectTarget::Package(_)))
    {
        return Vec::new();
    }
    let mut access = super::visibility::PackageAccess::at(workspace, caller);
    access.in_extension = caller.zip(position).is_some_and(|(uri, pos)| {
        super::workspace_objects::caller_extends(workspace, &targets, al_type, uri, pos)
    });
    package_entries(targets)
        .filter(|entry| access.object(entry))
        .map(|entry| {
            let object = al_symbols::composition::with_visible_extensions(
                &workspace.symbols,
                entry,
                |ext| !is_workspace_package(&ext.package) && access.object(ext),
            );
            ComposedMembers {
                object,
                access: access.clone(),
            }
        })
        .collect()
}

/// Platform-owned fields present on every table-backed `Record`.
///
/// These fields are not declared in application source or dependency symbol
/// packages, so object-member lookup cannot discover them. Leaving them to the
/// semantic bridge made native hover/completion incomplete and could produce a
/// false bridge match from an unrelated built-in class with the same member
/// name (for example `ErrorInfo.SystemId`).
pub(super) const RECORD_SYSTEM_FIELDS: [(&str, &str); 6] = [
    ("SystemId", "Guid"),
    ("SystemCreatedAt", "DateTime"),
    ("SystemCreatedBy", "Guid"),
    ("SystemModifiedAt", "DateTime"),
    ("SystemModifiedBy", "Guid"),
    ("SystemRowVersion", "BigInteger"),
];

fn record_system_field(receiver: &ResolvedType, member_name: &str) -> Option<ResolvedMember> {
    if !receiver.type_name.eq_ignore_ascii_case("Record") || receiver.type_subtype.is_none() {
        return None;
    }
    let (name, type_name) = RECORD_SYSTEM_FIELDS
        .iter()
        .find(|(name, _)| name.is_identifier(member_name))?;
    Some(ResolvedMember {
        name: (*name).to_string(),
        type_info: Some(ResolvedType {
            type_name: (*type_name).to_string(),
            type_subtype: None,
        }),
        uri: None,
        kind: ResolvedMemberKind::Field { range: None },
    })
}

/// A named column or control has its own identity. Its source can bind
/// to the same record field as an explicit member access.
pub(crate) enum AccessTarget {
    SectionName,
    /// An explicit receiver or inner with scope may own this name. Do not retry it as a bare use.
    UnresolvedReceiver,
    Member {
        receiver: ResolvedType,
        name: String,
        via: MemberAccess,
    },
}

pub(crate) enum MemberAccess {
    Explicit,
    RecordField,
    DataItemSource,
    // A bare use can belong to any enclosing record. Keep the field
    // selected while walking them, so the caller need not look it up again.
    ScopedField(Box<ResolvedMember>),
}

impl MemberAccess {
    pub(crate) fn resolve(
        self,
        workspace: &Workspace,
        uri: &Url,
        receiver: &ResolvedType,
        name: &str,
        arguments: Option<usize>,
        position: Position,
    ) -> Result<Option<ResolvedMember>, WorkspaceStateError> {
        if let Self::ScopedField(field) = self {
            return Ok(Some(*field));
        }
        let result = resolve_member_at(
            workspace,
            uri,
            receiver,
            name,
            ProcedureLookup::Call(arguments),
            Some(position),
        )?;
        Ok(result.filter(|m| {
            matches!(self, Self::Explicit) || matches!(m.kind, ResolvedMemberKind::Field { .. })
        }))
    }

    pub(crate) fn allows_local_source(&self) -> bool {
        matches!(self, Self::DataItemSource)
    }
}

pub(crate) fn record_type(table: String) -> ResolvedType {
    ResolvedType {
        type_name: "Record".into(),
        type_subtype: Some(table),
    }
}

/// Unqualified fields on pages and TableNo codeunits use the app default
/// unless the object header overrides it. Data item scopes are independent.
pub(crate) fn implicit_tables(
    workspace: &Workspace,
    uri: &Url,
    resolver: &al_syntax::TypeResolver<'_>,
    node: tree_sitter::Node<'_>,
) -> Vec<String> {
    let scopes = resolver.implicit_records(node);
    if scopes.is_empty() {
        return Vec::new();
    }
    let object = std::iter::once(node)
        .chain(binding::ancestors(node))
        .find(|n| n.kind() == "object_declaration");
    let kind = object
        .and_then(|n| n.child_by_field_name("kind"))
        .map(|k| k.kind());
    if matches!(kind, Some("kw_page" | "kw_pageextension" | "kw_codeunit")) {
        let file = uri.to_file_path().ok();
        let enabled = resolver
            .implicit_with_override(node, || {
                file.as_ref()
                    .map(|path| workspace.file_index.preprocessor_symbols_for(path))
                    .unwrap_or_default()
            })
            .unwrap_or_else(|| {
                !file.is_some_and(|path| workspace.file_index.no_implicit_with_for(&path))
            });
        if !enabled {
            return Vec::new();
        }
    }
    scopes
        .into_iter()
        .filter_map(|record| match record {
            RecordScope::Table(table) if kind == Some("kw_page") => {
                Some(super::type_text::source_object_name(&table))
            }
            RecordScope::Table(table) => Some(table),
            RecordScope::SourceTableOf(page) => page_source_table(workspace, uri, &page),
            RecordScope::With(_) | RecordScope::Base(_) => None,
        })
        .collect()
}

/// Completion often has no name node yet. Start from the scope of the
/// cursor and apply the same precedence as a reference to a finished name.
pub(crate) fn scoped_field(
    workspace: &Workspace,
    (uri, position): (&Url, Position),
    source: &[u8],
    resolver: &al_syntax::TypeResolver<'_>,
    node: tree_sitter::Node<'_>,
    field_name: &str,
    implicit_argument: bool,
) -> Result<Option<AccessTarget>, WorkspaceStateError> {
    let field_on = |receiver: ResolvedType| -> Result<Option<AccessTarget>, WorkspaceStateError> {
        let member = resolve_member_at(
            workspace,
            uri,
            &receiver,
            field_name,
            ProcedureLookup::ByName,
            Some(position),
        )?;
        Ok(member
            .filter(|m| matches!(m.kind, ResolvedMemberKind::Field { .. }))
            .map(|field| AccessTarget::Member {
                receiver,
                name: field_name.to_owned(),
                via: MemberAccess::ScopedField(Box::new(field)),
            }))
    };
    // An explicit with scope takes precedence over local variables.
    for value in binding::with_records(node) {
        let Ok(expr) = value.utf8_text(source) else {
            return Ok(Some(AccessTarget::UnresolvedReceiver));
        };
        let Some(receiver) = resolve_receiver(workspace, uri, resolver, expr, position)?
            .filter(|ty| ty.type_name.is_identifier("Record"))
        else {
            return Ok(Some(AccessTarget::UnresolvedReceiver));
        };
        // Only a known inner record can prove a field is absent and
        // allow lookup to continue in an outer with scope.
        if receiver
            .type_subtype
            .as_deref()
            .is_none_or(|table| receiver_targets(workspace, Some(uri), table, "Record").is_empty())
        {
            return Ok(Some(AccessTarget::UnresolvedReceiver));
        }
        if let Some(target) = field_on(receiver)? {
            return Ok(Some(target));
        }
    }
    // Locals precede the implicit record, globals follow it. A
    // record's field argument bypasses locals: SetRange(Name, Name).
    let variable = resolver.resolve_type(field_name, position.into());
    if implicit_argument
        || variable
            .as_ref()
            .is_none_or(|v| v.scope == al_syntax::VariableScope::Global)
    {
        for table in implicit_tables(workspace, uri, resolver, node) {
            if let Some(target) = field_on(record_type(table))? {
                return Ok(Some(target));
            }
        }
    }
    // The table's own fields are visible even with NoImplicitWith, after
    // globals. In a field argument, a conflicting variable needs Rec.
    if variable.is_none() {
        if let Some(table) = binding::ancestors(node)
            .find(|n| binding::is_table(*n))
            .and_then(|object| binding::table_name(object, source))
        {
            return field_on(record_type(table));
        }
    }
    Ok(None)
}

pub(crate) fn access_target(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    resolver: &al_syntax::TypeResolver<'_>,
    node: tree_sitter::Node<'_>,
    position: Position,
) -> Result<Option<AccessTarget>, WorkspaceStateError> {
    use al_syntax::binding::{dataitem_binding, DataItemBinding};
    if let Some(owner) = super::property_fields::owner(node, text.as_bytes()) {
        return Ok(Some(
            super::property_fields::access(workspace, uri, node, text.as_bytes(), owner)
                .unwrap_or(AccessTarget::UnresolvedReceiver),
        ));
    }
    match dataitem_binding(node, text.as_bytes()) {
        Some(DataItemBinding::Name) => return Ok(Some(AccessTarget::SectionName)),
        Some(DataItemBinding::Source { table }) => {
            return Ok(
                al_syntax::node_text_clean(node, text.as_bytes()).map(|name| {
                    AccessTarget::Member {
                        receiver: ResolvedType {
                            type_name: "Record".into(),
                            type_subtype: Some(table),
                        },
                        name,
                        via: MemberAccess::DataItemSource,
                    }
                }),
            );
        }
        None => {}
    }
    // Sales.Validate(Name, Name) binds only the first argument to Sales.
    // A codeunit can expose a procedure named Validate with ordinary values.
    let source = text.as_bytes();
    let name = binding::outermost_name(node);
    if binding::is_page_control_name(name) {
        return Ok(Some(AccessTarget::SectionName));
    }
    let mut field_receiver = None;
    let mut implicit_argument = false;
    if let Some(argument) = binding::field_argument(name, source) {
        // Resolving the raw prefix by name loses overload arguments. Use the
        // same parsed chain as ordinary member access, including comments.
        let method = binding::ancestors(name)
            .find(|n| n.kind() == "argument_list")
            .and_then(|args| args.parent()?.child_by_field_name("member"));
        let chain = method.and_then(super::access_path::Receiver::before_member);
        let receiver = if let Some(chain) = chain {
            let site = crate::queries::call_context::CallContext::new(
                workspace, uri, text, tree, position,
            );
            site.resolve_chain(chain)?
        } else if let Some(expr) = argument.receiver_text(source) {
            resolve_receiver(workspace, uri, resolver, expr, position)?
        } else {
            implicit_argument = true;
            None
        };
        if !implicit_argument && receiver.is_none() {
            return Ok(Some(AccessTarget::UnresolvedReceiver));
        }
        field_receiver =
            receiver.filter(|ty| ty.type_name.is_identifier("Record") && ty.type_subtype.is_some());
        // A source procedure named Validate takes ordinary expressions.
        // Let lexical lookup bind them, including same-named parameters.
        if let (Some(record), Some(method)) = (&field_receiver, method) {
            if let Some(method_name) = al_syntax::node_text_clean(method, source) {
                if crate::queries::signature::shadows_record_method(
                    workspace,
                    uri,
                    position,
                    record,
                    &method_name,
                    super::calls::argument_count(method),
                ) {
                    field_receiver = None;
                }
            }
        }
    } else if name.parent().is_some_and(|n| n.kind() == "key_field_list") {
        field_receiver = al_syntax::binding::ancestors(name)
            .find(|n| al_syntax::binding::is_table(*n))
            .and_then(|table| al_syntax::binding::table_name(table, source))
            .map(|table| ResolvedType {
                type_name: "Record".into(),
                type_subtype: Some(table),
            });
    }
    if let Some(receiver) = field_receiver {
        return Ok(
            al_syntax::node_text_clean(name, source).map(|name| AccessTarget::Member {
                receiver,
                name,
                via: MemberAccess::RecordField,
            }),
        );
    }
    if binding::is_bare_use(name, source) && !binding::is_call(name) {
        if let Some(field_name) = al_syntax::node_text_clean(name, source) {
            if let Some(field) = scoped_field(
                workspace,
                (uri, position),
                source,
                resolver,
                name,
                &field_name,
                implicit_argument,
            )? {
                return Ok(Some(field));
            }
        }
    }
    let Some(access) = super::access_path::access_path_at_node(node, text, position) else {
        return Ok(None);
    };
    tracing::debug!(
        receiver = %access.receiver, member = %access.member, kind = ?access.kind,
        "resolving member access"
    );
    let parsed = super::access_path::Receiver::before_member(name);
    let receiver = if let Some(chain) = parsed.filter(|_| access.kind == super::AccessKind::Member)
    {
        let site =
            crate::queries::call_context::CallContext::new(workspace, uri, text, tree, position);
        site.resolve_chain(chain)?
    } else {
        resolve_receiver(workspace, uri, resolver, &access.receiver, position)?
    };
    if receiver.is_none()
        && name
            .parent()
            .is_some_and(|n| n.kind() == "parenthesized_block")
    {
        return Ok(Some(AccessTarget::UnresolvedReceiver));
    }
    Ok(receiver.map(|receiver| AccessTarget::Member {
        receiver,
        name: access.member,
        via: MemberAccess::Explicit,
    }))
}

pub(crate) fn resolve_member(
    workspace: &Workspace,
    uri: &Url,
    receiver: &ResolvedType,
    member_name: &str,
) -> Result<Option<ResolvedMember>, WorkspaceStateError> {
    resolve_member_at(
        workspace,
        uri,
        receiver,
        member_name,
        ProcedureLookup::ByName,
        None,
    )
}

/// `target_name` is decoded by the access path. A quote at either end is
/// part of the name, even when it is the last character of a method name.
/// The access position distinguishes objects that share a line in one file.
pub(crate) fn resolve_member_at(
    workspace: &Workspace,
    uri: &Url,
    receiver: &ResolvedType,
    target_name: &str,
    lookup: ProcedureLookup,
    position: Option<Position>,
) -> Result<Option<ResolvedMember>, WorkspaceStateError> {
    let cache = workspace
        .semantic_cache
        .read()
        .map_err(|_| WorkspaceStateError::Poisoned {
            component: "semantic_cache",
        })?;
    let caller_path = uri.to_file_path().ok();
    let caller = caller_path
        .as_deref()
        .map(|path| super::workspace_objects::Caller { path, position });
    let result = (|| {
        tracing::debug!(
            receiver = %receiver.type_name,
            receiver_subtype = ?receiver.type_subtype,
            member = %target_name,
            "resolve_member: start"
        );

        if let Some(subtype) = receiver.type_subtype.as_deref() {
            let targets = receiver_targets(workspace, Some(uri), subtype, &receiver.type_name);
            if let Some((path, object)) = targets.iter().find_map(ObjectTarget::source) {
                let object_name = &object.name;
                // An object declared in two files gets the caller's own file
                // first, then the first of the others, by path, that has the
                // member.
                let mut paths = super::workspace_objects::duplicate_declarations(
                    workspace,
                    path,
                    object_name,
                    &receiver.type_name,
                );
                if let Some(own) = paths
                    .iter()
                    .position(|path| Some(path.as_path()) == caller_path.as_deref())
                {
                    paths[..=own].rotate_right(1);
                }
                for path in paths {
                    let Some(info) = workspace.file_index.object_info_named(
                        &path,
                        object_name,
                        Some(&object.kind),
                    ) else {
                        continue;
                    };
                    if let Some(member) =
                        workspace_member(workspace, &path, target_name, lookup, caller, info.range)
                            .ok()?
                    {
                        tracing::debug!(
                            member = %target_name,
                            result = "workspace_member",
                            found = %member.name,
                            "resolve_member: found in workspace file"
                        );
                        return Some(member);
                    }
                }
            }

            if let Some(member) = workspace_extension_member(
                workspace,
                &receiver.type_name,
                subtype,
                &targets,
                target_name,
                lookup,
                caller,
            )
            .ok()?
            {
                tracing::debug!(
                    member = %target_name,
                    result = "workspace_extension_member",
                    found = %member.name,
                    "resolve_member: found in a workspace extension"
                );
                return Some(member);
            }

            for members in
                composed_for_targets(workspace, targets, &receiver.type_name, Some(uri), position)
            {
                let package = &members.object.base.package;
                for method in members.methods() {
                    if method.name.is_identifier(target_name) {
                        tracing::debug!(
                            member = %target_name,
                            result = "Procedure",
                            source = "symbol_index",
                            package = %package,
                            "resolve_member: found method in symbol index"
                        );
                        return Some(ResolvedMember {
                            name: method.name.clone(),
                            type_info: method.return_type.as_deref().map(parse_type_expr),

                            uri: None,
                            kind: ResolvedMemberKind::Procedure {
                                range: None,
                                signature: format_method_signature(
                                    method.name.as_str(),
                                    &method.parameters,
                                    method.return_type.as_deref(),
                                ),
                                documentation: None,
                            },
                        });
                    }
                }

                for field in members.fields() {
                    if field.name.is_identifier(target_name) {
                        tracing::debug!(
                            member = %target_name,
                            result = "Field",
                            source = "symbol_index",
                            package = %package,
                            "resolve_member: found field in symbol index"
                        );
                        return Some(ResolvedMember {
                            name: field.name.clone(),
                            type_info: Some(parse_type_expr(&field.type_name)),

                            uri: None,
                            kind: ResolvedMemberKind::Field { range: None },
                        });
                    }
                }

                for value in members.enum_values() {
                    if value.name.is_identifier(target_name) {
                        tracing::debug!(
                            member = %target_name,
                            result = "EnumValue",
                            source = "symbol_index",
                            package = %package,
                            "resolve_member: found enum value in symbol index"
                        );
                        return Some(ResolvedMember {
                            name: value.name.clone(),
                            type_info: Some(ResolvedType {
                                type_name: "Enum".to_string(),
                                type_subtype: Some(subtype.to_string()),
                            }),

                            uri: None,
                            kind: ResolvedMemberKind::EnumValue { range: None },
                        });
                    }
                }
            }
        }

        if let Some(field) = record_system_field(receiver, target_name) {
            tracing::debug!(
                member = %target_name,
                result = "Field",
                source = "platform_system_field",
                "resolve_member: found implicit record system field"
            );
            return Some(field);
        }

        if let Some(builtin) = builtin_for(&cache, receiver) {
            for method in builtin_methods(workspace, Some(uri), builtin, receiver) {
                if method.name.is_identifier(target_name) {
                    tracing::debug!(
                        member = %target_name,
                        result = "BuiltinMethod",
                        builtin_type = %builtin.name,
                        "resolve_member: found in builtins"
                    );
                    return Some(ResolvedMember {
                        name: method.name.clone(),
                        type_info: method.return_type.as_deref().map(parse_type_expr),

                        uri: None,
                        kind: ResolvedMemberKind::BuiltinMethod {
                            signature: format_builtin_signature(&method),
                            documentation: if method.documentation.is_empty() {
                                None
                            } else {
                                Some(format_xml_doc(&method.documentation))
                            },
                        },
                    });
                }
            }
        }

        tracing::debug!(
            receiver = %receiver.type_name,
            receiver_subtype = ?receiver.type_subtype,
            member = %target_name,
            "resolve_member: no match found"
        );
        None
    })();
    Ok(result)
}

/// Resolve ALL overloads of a builtin method for hover/signature display.
pub(crate) fn resolve_builtin_overloads(
    workspace: &Workspace,
    uri: &Url,
    receiver: &ResolvedType,
    target_name: &str,
) -> Result<Vec<ResolvedMember>, WorkspaceStateError> {
    let mut results = Vec::new();
    let cache = workspace
        .semantic_cache
        .read()
        .map_err(|_| WorkspaceStateError::Poisoned {
            component: "semantic_cache",
        })?;
    if let Some(builtin) = builtin_for(&cache, receiver) {
        for method in builtin_methods(workspace, Some(uri), builtin, receiver) {
            if method.name.is_identifier(target_name) {
                results.push(ResolvedMember {
                    name: method.name.clone(),
                    type_info: method.return_type.as_deref().map(parse_type_expr),

                    uri: None,
                    kind: ResolvedMemberKind::BuiltinMethod {
                        signature: format_builtin_signature(&method),
                        documentation: if method.documentation.is_empty() {
                            None
                        } else {
                            Some(format_xml_doc(&method.documentation))
                        },
                    },
                });
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::MethodSymbol;
    use al_syntax::AlParser;

    use crate::resolution::test_support::{
        builtin_method, field, resolve_expression_type, resolve_member, table_entry,
        table_ext_entry, workspace_with,
    };

    #[test]
    fn qualified_package_receivers_match_only_the_selected_namespace() {
        use crate::resolution::test_support::completion_items_for_receiver;
        let mut accounts = table_entry(18, "Customer", vec![field(2, "Name", "Text[100]")]);
        accounts.namespace = "Microsoft.Sales.Customer".into();
        let mut unrelated = table_entry(50120, "Customer", vec![field(3, "Noise", "Integer")]);
        unrelated.namespace = "Sample.Test".into();
        let ws = workspace_with(vec![unrelated, accounts]);
        let uri = Url::parse("file:///UseCustomer.al").unwrap();
        let receiver = parse_type_expr("Record microsoft.Sales.customer.Customer");
        let labels = |receiver: &ResolvedType| {
            completion_items_for_receiver(&ws, receiver)
                .into_iter()
                .map(|item| item.label)
                .collect::<Vec<_>>()
        };
        let actual = labels(&receiver);
        assert!(actual.iter().any(|name| name == "Name"), "{actual:?}");
        assert!(!actual.iter().any(|name| name == "Noise"));
        assert_eq!(
            resolve_member(&ws, &uri, &receiver, "Name")
                .unwrap()
                .type_info
                .unwrap()
                .type_name,
            "Text[100]"
        );
        let missing = parse_type_expr("Record Wrong.Area.Customer");
        assert!(resolve_member(&ws, &uri, &missing, "Name").is_none());
        assert!(!labels(&missing)
            .iter()
            .any(|name| name == "Noise" || name == "Name"));
    }

    #[test]
    fn qualified_package_lookups_preserve_quotes_and_literal_dots() {
        let mut namespaced =
            table_entry(50100, "Sales. \"Memo\"", vec![field(1, "Correct", "Date")]);
        namespaced.namespace = "Sample.Sales".into();
        let literal = table_entry(50101, "Sales.Memo", vec![field(2, "Literal", "Code")]);
        let ws = workspace_with(vec![namespaced, literal]);
        let uri = Url::parse("file:///UseMemo.al").unwrap();
        for (ty, field) in [
            (r#"Record Sample.Sales."Sales. ""Memo""""#, "Correct"),
            (r#"Record "Sales.Memo""#, "Literal"),
        ] {
            let receiver = parse_type_expr(ty);
            assert!(
                resolve_member(&ws, &uri, &receiver, field).is_some(),
                "{ty} {receiver:?}"
            );
        }
    }

    #[test]
    fn resolve_member_finds_extension_added_field() {
        let ws = workspace_with(vec![
            table_entry(18, "Customer", vec![field(1, "No.", "Code")]),
            table_ext_entry(
                50100,
                "Cust Ext",
                "Customer",
                vec![field(50100, "Loyalty Points", "Integer")],
                vec![MethodSymbol {
                    name: "AddPoints".into(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
            ),
        ]);
        let uri = Url::parse("file:///x.al").unwrap();
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let field = resolve_member(&ws, &uri, &receiver, "Loyalty Points")
            .expect("extension-added field should resolve");
        assert!(matches!(field.kind, ResolvedMemberKind::Field { .. }));

        let method = resolve_member(&ws, &uri, &receiver, "AddPoints")
            .expect("extension-added method should resolve");
        assert!(matches!(method.kind, ResolvedMemberKind::Procedure { .. }));

        assert!(resolve_member(&ws, &uri, &receiver, "No.").is_some());
    }

    /// Writes a NAVX package whose `NavxManifest.xml` is `manifest`.
    /// Copied from the `queries::source` tests.
    fn write_package(
        path: &std::path::Path,
        manifest: &str,
        symbols: &str,
        sources: &[(&str, &str)],
    ) {
        use std::io::Write;
        let mut archive_bytes = Vec::new();
        {
            let mut archive = zip::ZipWriter::new(std::io::Cursor::new(&mut archive_bytes));
            let options = zip::write::SimpleFileOptions::default();
            archive.start_file("NavxManifest.xml", options).unwrap();
            archive.write_all(manifest.as_bytes()).unwrap();
            archive.start_file("SymbolReference.json", options).unwrap();
            archive.write_all(symbols.as_bytes()).unwrap();
            for (zip_path, body) in sources {
                archive.start_file(*zip_path, options).unwrap();
                archive.write_all(body.as_bytes()).unwrap();
            }
            archive.finish().unwrap();
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"NAVX");
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 28]);
        bytes.extend_from_slice(&archive_bytes);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn composed_members_follow_each_base_entry() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = |app_id: &str, name: &str| {
            format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<Package><App Id="{app_id}" Name="{name}" Publisher="Test" Version="1.0.0.0" /></Package>"#
            )
        };
        let p1 = directory.path().join("P1.app");
        let p2 = directory.path().join("P2.app");
        let p3 = directory.path().join("P3.app");
        write_package(
            &p1,
            &manifest("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "P1"),
            r#"{ "Tables": [ { "Id": 50100, "Name": "Setup", "Fields": [ { "Id": 1, "Name": "F1", "TypeDefinition": { "Name": "Code" } } ] } ] }"#,
            &[],
        );
        write_package(
            &p2,
            &manifest("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "P2"),
            r#"{ "Tables": [ { "Id": 50100, "Name": "Setup", "Fields": [ { "Id": 1, "Name": "F2", "TypeDefinition": { "Name": "Code" } } ] } ] }"#,
            &[],
        );
        // P3 extends the P1 table. The target carries P1's app id without dashes.
        write_package(
            &p3,
            &manifest("cccccccc-cccc-cccc-cccc-cccccccccccc", "P3"),
            r##"{ "TableExtensions": [ { "Id": 50101, "Name": "Setup Ext", "Target": "#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#Setup", "Fields": [ { "Id": 50101, "Name": "X1", "TypeDefinition": { "Name": "Code" } } ] } ] }"##,
            &[],
        );

        let workspace = Workspace::new();
        workspace.symbols.load_packages(&[&p1, &p2, &p3]).unwrap();

        let members = composed_members_for(&workspace, "Setup", "Record", None);
        assert_eq!(members.len(), 2);
        let field_names = |package: &str| -> Vec<String> {
            let mut names: Vec<String> = members
                .iter()
                .filter(|member| member.object.base.package == package)
                .flat_map(|member| member.fields().map(|field| field.name.clone()))
                .collect();
            names.sort();
            names
        };
        assert_eq!(field_names("P1"), vec!["F1", "X1"]);
        assert_eq!(field_names("P2"), vec!["F2"]);
    }

    #[test]
    fn resolve_expression_type_empty_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///x.al").unwrap();
        let mut parser = AlParser::new();
        let parsed = parser.parse("");
        assert!(
            resolve_expression_type(&ws, &uri, "", &parsed.tree, "   ", Position::default())
                .is_none()
        );
    }

    #[test]
    fn resolve_expression_type_resolves_object_from_symbol_index() {
        let ws = workspace_with(vec![table_entry(18, "Customer", vec![])]);
        let uri = Url::parse("file:///x.al").unwrap();
        let mut parser = AlParser::new();
        let parsed = parser.parse("codeunit 1 X { }");
        let ty = resolve_expression_type(
            &ws,
            &uri,
            "codeunit 1 X { }",
            &parsed.tree,
            "Customer",
            Position::default(),
        )
        .expect("object resolves from symbol index");
        assert_eq!(ty.type_subtype.as_deref(), Some("Customer"));
    }

    #[test]
    fn resolve_expression_type_unknown_name_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///x.al").unwrap();
        let mut parser = AlParser::new();
        let parsed = parser.parse("codeunit 1 X { }");
        assert!(resolve_expression_type(
            &ws,
            &uri,
            "codeunit 1 X { }",
            &parsed.tree,
            "NoSuchThing",
            Position::default()
        )
        .is_none());
    }

    #[test]
    fn resolve_member_unknown_member_returns_none() {
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code")],
        )]);
        let uri = Url::parse("file:///x.al").unwrap();
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };
        assert!(resolve_member(&ws, &uri, &receiver, "DoesNotExist").is_none());
    }

    #[test]
    fn resolve_member_returns_field_type_info() {
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code[20]")],
        )]);
        let uri = Url::parse("file:///x.al").unwrap();
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };
        let member = resolve_member(&ws, &uri, &receiver, "No.").expect("field resolves");
        let info = member.type_info.expect("field has a type");
        assert_eq!(info.type_name, "Code[20]");
    }

    #[test]
    fn resolve_member_returns_implicit_record_system_field_without_packages() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///x.al").unwrap();
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let member =
            resolve_member(&ws, &uri, &receiver, "systemid").expect("SystemId resolves natively");
        assert_eq!(member.name, "SystemId");
        assert_eq!(
            member.type_info.expect("SystemId has a type").type_name,
            "Guid"
        );
        assert!(matches!(member.kind, ResolvedMemberKind::Field { .. }));
    }

    #[test]
    fn resolve_member_uses_the_receivers_builtin_class() {
        let ws = Workspace::new();
        al_workspace::set_builtins(
            &ws,
            vec![
                al_semantic::BuiltinType {
                    name: "JsonArrayClass".to_string(),
                    methods: vec![builtin_method("ReadFrom", "ArrayResult")],
                    enum_values: Vec::new(),
                },
                al_semantic::BuiltinType {
                    name: "JsonObjectClass".to_string(),
                    methods: vec![builtin_method("ReadFrom", "ObjectResult")],
                    enum_values: Vec::new(),
                },
            ],
            "test",
        );
        let uri = Url::parse("file:///x.al").unwrap();
        let receiver = ResolvedType {
            type_name: "JsonObject".to_string(),
            type_subtype: None,
        };

        let member = resolve_member(&ws, &uri, &receiver, "ReadFrom")
            .expect("JsonObject.ReadFrom resolves from JsonObjectClass");
        assert_eq!(
            member
                .type_info
                .expect("ReadFrom has a return type")
                .type_name,
            "ObjectResult"
        );
    }

    /// `Token.AsValue().AsText()`: the receiver of AsText is what AsValue
    /// returns. A call step used to be looked up as a member named
    /// `AsValue()`, parentheses included, and resolved to nothing.
    #[test]
    fn resolve_expression_type_follows_a_call_step() {
        let ws = Workspace::new();
        al_workspace::set_builtins(
            &ws,
            vec![
                al_semantic::BuiltinType {
                    name: "JsonTokenClass".to_string(),
                    methods: vec![builtin_method("AsValue", "JsonValue")],
                    enum_values: Vec::new(),
                },
                al_semantic::BuiltinType {
                    name: "JsonValueClass".to_string(),
                    methods: vec![builtin_method("AsText", "Text")],
                    enum_values: Vec::new(),
                },
            ],
            "test",
        );
        let uri = Url::parse("file:///x.al").unwrap();
        let text = "codeunit 1 X\n{\n    procedure P()\n    var\n        Token: JsonToken;\n    begin\n        Token.AsValue().AsText();\n    end;\n}";
        let parsed = AlParser::parse_quick(text);
        let position = Position {
            line: 6,
            character: 10,
        };
        let receiver =
            resolve_expression_type(&ws, &uri, text, &parsed.tree, "Token.AsValue()", position)
                .expect("the call step resolves to its return type");
        assert_eq!(receiver.type_name, "JsonValue");
        let member = resolve_member(&ws, &uri, &receiver, "AsText").expect("AsText on JsonValue");
        assert_eq!(member.type_info.expect("return type").type_name, "Text");
    }

    #[test]
    fn resolve_expression_type_maps_static_builtin_identifier_to_class() {
        let ws = Workspace::new();
        al_workspace::set_builtins(
            &ws,
            vec![al_semantic::BuiltinType {
                name: "TaskSchedulerClass".to_string(),
                methods: vec![builtin_method("CreateTask", "Guid")],
                enum_values: Vec::new(),
            }],
            "test",
        );
        let uri = Url::parse("file:///x.al").unwrap();
        let text = "codeunit 1 X { trigger OnRun() begin TaskScheduler.CreateTask(); end; }";
        let parsed = AlParser::parse_quick(text);

        let resolved = resolve_expression_type(
            &ws,
            &uri,
            text,
            &parsed.tree,
            "TaskScheduler",
            Position::default(),
        )
        .expect("TaskScheduler resolves from TaskSchedulerClass");
        assert_eq!(resolved.type_name, "TaskSchedulerClass");
    }
}
