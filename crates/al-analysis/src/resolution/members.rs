//! Resolving an expression to a type, and a member on that type.
//!
//! A member can come from workspace source, from a composed symbol-package
//! object (base plus its extensions), from the platform-owned system fields
//! every `Record` carries, or from the CodeAnalysis builtin catalog. The order
//! below is the order those sources are consulted.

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
    receiver_object, workspace_extension_member, workspace_member, workspace_object_type,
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
/// MyText.Contains). Only generic methods need to be cloned for substitution.
pub(crate) fn builtin_methods<'a>(
    builtin: &'a al_semantic::BuiltinType,
    receiver: &'a ResolvedType,
) -> impl Iterator<Item = Cow<'a, al_semantic::BuiltinMethod>> + 'a {
    let static_access = receiver.type_name.ends_with("Class");
    let arguments = collection_arguments(&receiver.type_name);
    builtin
        .methods
        .iter()
        .filter(move |method| method.is_static == static_access)
        .map(move |method| {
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
    let expr = expr.trim();
    if expr.is_empty() {
        tracing::debug!("resolve_type: empty expression");
        return Ok(None);
    }

    if let Some((lhs, _)) = split_last(expr, "::") {
        tracing::debug!(expr = %expr, lhs = %lhs, "resolve_type: scope split, recursing on lhs");
        return resolve_expression_type(workspace, uri, text, tree, lhs, position);
    }

    if let Some((lhs, rhs)) = split_last(expr, ".") {
        tracing::debug!(expr = %expr, lhs = %lhs, rhs = %rhs, "resolve_type: dot split, resolving receiver then member");
        let Some(receiver) = resolve_expression_type(workspace, uri, text, tree, lhs, position)?
        else {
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
    let resolver = al_syntax::TypeResolver::new(tree, text);
    if let Some(decl) = resolver.resolve_type(expr, position.into()) {
        tracing::debug!(
            expr = %expr,
            type_name = %decl.type_name,
            type_subtype = ?decl.type_subtype,
            "resolve_type: found via TypeResolver"
        );
        return Ok(Some(ResolvedType {
            type_name: decl.type_name,
            type_subtype: decl.type_subtype.or_else(|| {
                // TypeResolver reads simple subtypes. A namespace-qualified
                // subtype has a separate grammar node under the type.
                let name = tree
                    .root_node()
                    .descendant_for_byte_range(decl.range.start_byte, decl.range.end_byte)?;
                let declaration = al_syntax::binding::outermost_name(name).parent()?;
                let ty = declaration
                    .child_by_field_name("type")
                    .or_else(|| declaration.child_by_field_name("return_type"))?;
                let mut cursor = ty.walk();
                let qualified = ty
                    .named_children(&mut cursor)
                    .find(|n| n.kind() == "qualified_name")?;
                Some(qualified.utf8_text(text.as_bytes()).ok()?.to_string())
            }),
        }));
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

/// Merged members of one object (base plus its extensions), tagged with the
/// owning package for diagnostic logging.
pub(crate) struct ComposedMembers {
    pub(super) package: String,
    pub(crate) methods: Vec<al_symbols::MethodSymbol>,
    pub(super) fields: Vec<al_symbols::FieldSymbol>,
    pub(super) enum_values: Vec<al_symbols::EnumValueSymbol>,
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

/// Composed (base + extension) members of every object sharing `name`.
///
/// `get_by_name` returns only the entries indexed under `name` itself, which
/// excludes the extension objects that add fields/methods/enum-values (they
/// are indexed under their own names and tracked via the `extends` relation).
/// For each non-extension entry we therefore pull the composed view from
/// `get_composed_for_entry`, which merges the base with the extensions that
/// target its package, so callers see extension-added members. Extension entries that
/// happen to share the name are returned with their raw members (composition
/// would return `None` for them).
pub(crate) fn composed_members_for(
    workspace: &Workspace,
    name: &str,
    al_type: &str,
) -> Vec<ComposedMembers> {
    use al_symbols::source_availability::is_workspace_package;
    let mut out = Vec::new();
    for entry in workspace.symbols.get_by_name(name) {
        // The index's workspace entries change only on a call graph build, so
        // after an edit they hold removed or renamed members. Callers read
        // workspace objects and their extensions from source.
        if is_workspace_package(&entry.package) || !package_object_matches(entry.kind, al_type) {
            continue;
        }
        if entry.kind.is_extension() {
            out.push(ComposedMembers {
                package: entry.package.clone(),
                methods: entry.methods.clone(),
                fields: entry.fields.clone(),
                enum_values: entry.enum_values.clone(),
            });
            continue;
        }
        match workspace.symbols.get_composed_for_entry(&entry) {
            Some(composed)
                if composed
                    .extensions
                    .iter()
                    .any(|extension| is_workspace_package(&extension.package)) =>
            {
                let package_extensions = composed
                    .extensions
                    .iter()
                    .filter(|extension| !is_workspace_package(&extension.package));
                let mut members = ComposedMembers {
                    package: entry.package.clone(),
                    methods: composed.base.methods.clone(),
                    fields: composed.base.fields.clone(),
                    enum_values: composed.base.enum_values.clone(),
                };
                for extension in package_extensions {
                    members.methods.extend(extension.methods.iter().cloned());
                    members.fields.extend(extension.fields.iter().cloned());
                    members
                        .enum_values
                        .extend(extension.enum_values.iter().cloned());
                }
                out.push(members);
            }
            Some(composed) => out.push(ComposedMembers {
                package: entry.package.clone(),
                methods: composed.all_methods.clone(),
                fields: composed.all_fields.clone(),
                enum_values: composed.all_enum_values.clone(),
            }),
            None => out.push(ComposedMembers {
                package: entry.package.clone(),
                methods: entry.methods.clone(),
                fields: entry.fields.clone(),
                enum_values: entry.enum_values.clone(),
            }),
        }
    }
    out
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
/// `line` is the access's line in `uri`, which tells two objects of one
/// file apart.
pub(crate) fn resolve_member_at(
    workspace: &Workspace,
    uri: &Url,
    receiver: &ResolvedType,
    target_name: &str,
    lookup: ProcedureLookup,
    line: Option<u32>,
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
        .map(|path| super::workspace_objects::Caller { path, line });
    let result = (|| {
        tracing::debug!(
            receiver = %receiver.type_name,
            receiver_subtype = ?receiver.type_subtype,
            member = %target_name,
            "resolve_member: start"
        );

        if let Some(subtype) = receiver.type_subtype.as_deref() {
            if let Some((path, object_name)) =
                receiver_object(workspace, Some(uri), subtype, &receiver.type_name)
            {
                // An object declared in two files gets the caller's own file
                // first, then the first of the others, by path, that has the
                // member.
                let mut paths = super::workspace_objects::duplicate_declarations(
                    workspace,
                    &path,
                    &object_name,
                    &receiver.type_name,
                );
                if let Some(own) = paths
                    .iter()
                    .position(|path| Some(path.as_path()) == caller_path.as_deref())
                {
                    paths[..=own].rotate_right(1);
                }
                for path in paths {
                    if let Some(member) =
                        workspace_member(workspace, &path, target_name, lookup, caller, |object| {
                            object.name.is_identifier(&object_name)
                        })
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

            for members in composed_members_for(workspace, subtype, &receiver.type_name) {
                let ComposedMembers {
                    package,
                    methods,
                    fields,
                    enum_values,
                } = &members;
                for method in methods {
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

                for field in fields {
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

                for value in enum_values {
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
            for method in builtin_methods(builtin, receiver) {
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
        for method in builtin_methods(builtin, receiver) {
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

        let members = composed_members_for(&workspace, "Setup", "Record");
        assert_eq!(members.len(), 2);
        let field_names = |package: &str| -> Vec<String> {
            let mut names: Vec<String> = members
                .iter()
                .filter(|member| member.package == package)
                .flat_map(|member| member.fields.iter().map(|field| field.name.clone()))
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
