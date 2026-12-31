//! Hover information query.

use al_syntax::IdentifierText;
use url::Url;

use super::{Position, Range};
use crate::resolution::{self, ResolvedMemberKind};
use al_workspace::{Workspace, WorkspaceStateError};

/// Why a hover query failed.
///
/// `hover_native` can only hit workspace state; `hover_full` adds the
/// CodeAnalysis bridge, so the pair differs by one variant rather than by
/// error type.
#[derive(Debug, thiserror::Error)]
pub enum HoverError {
    #[error(transparent)]
    WorkspaceState(#[from] WorkspaceStateError),
    #[error("semantic hover bridge failed: {0}")]
    Bridge(#[from] al_semantic::SemanticError),
}

/// Hover result: markdown content and optional highlight range.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HoverResult {
    pub contents: String,
    pub range: Option<Range>,
}

/// Hover from workspace state alone, without the .NET CodeAnalysis bridge.
///
/// [`hover_full`] is what the LSP and daemon entry points call; this is the
/// half of it that needs no bridge, which is what the benches and the
/// integration tests want.
pub fn hover_native(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<HoverResult>, WorkspaceStateError> {
    Ok(match lookup(workspace, uri, position)? {
        Lookup::Known(info) => Some(info),
        Lookup::Text | Lookup::Unresolved => None,
    })
}

enum Lookup {
    Known(HoverResult),
    Text,
    Unresolved,
}

fn lookup(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Lookup, WorkspaceStateError> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(Lookup::Unresolved);
    };
    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(Lookup::Text);
    };
    // Documentation comments have token children. An attribute string can
    // name a real event or handler, unlike a string in a normal expression.
    let kind = node.kind();
    if kind == "comment"
        || kind.starts_with("doc_comment_")
        || (matches!(kind, "string" | "verbatim_string")
            && !std::iter::successors(node.parent(), |n| n.parent())
                .any(|n| n.kind() == "attribute"))
    {
        return Ok(Lookup::Text);
    }
    Ok(
        match hover_at_node(workspace, uri, position, &text, &tree, node)? {
            Some(info) => Lookup::Known(info),
            None => Lookup::Unresolved,
        },
    )
}

fn hover_at_node(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    text: &str,
    tree: &tree_sitter::Tree,
    node: tree_sitter::Node<'_>,
) -> Result<Option<HoverResult>, WorkspaceStateError> {
    let source = text.as_bytes();
    let node_text = node.utf8_text(source).unwrap_or("");
    let clean_name = al_syntax::clean_identifier(node_text);
    let clean_name = clean_name.as_str();

    if clean_name.is_empty() {
        tracing::debug!("hover: empty clean_name, returning None");
        return Ok(None);
    }

    tracing::debug!(
        name = %clean_name, node_kind = %node.kind(),
        line = position.line, character = position.character,
        "hover: looking up symbol"
    );
    let node_range: Range = al_syntax::ts_range_to_syntax(&node.range(), source).into();
    if resolution::calls::is_recovered_call(node) {
        return Ok(None);
    }
    if let Some(field) = resolution::field_header_at(text, node) {
        let contents = format!(
            "```al\nfield({}; {}; {})\n```\n*(table field)*",
            field.id, field.name, field.ty
        );
        return Ok(Some(HoverResult {
            contents,
            range: Some(field.range),
        }));
    }
    let object_hover = |target| HoverResult {
        contents: match target {
            resolution::ObjectTarget::Source { info, .. } => format_workspace_object(&info),
            resolution::ObjectTarget::Package(entry) => format_symbol_hover(&entry),
        },
        range: Some(node_range),
    };
    if let Some(reference) = super::definition::type_reference_at(node, source) {
        return Ok(reference
            .resolve(workspace, uri, clean_name)
            .map(object_hover));
    }
    let call = resolution::calls::CallSyntax::at(node);
    let arguments = call.argument_count();
    let object_scope = super::definition::object_scope_keyword(text, node.start_byte());

    let resolver = al_syntax::TypeResolver::new(tree, text);
    match resolution::access_target(workspace, uri, text, tree, &resolver, node, position)? {
        Some(
            resolution::AccessTarget::SectionName | resolution::AccessTarget::UnresolvedReceiver,
        ) => return Ok(None),
        Some(resolution::AccessTarget::Member {
            receiver,
            name,
            via,
        }) => {
            let local_source = via.allows_local_source();
            if let Some(member) =
                via.resolve(workspace, uri, &receiver, &name, arguments, position)?
            {
                let value = match member.kind {
                    ResolvedMemberKind::Variable { scope, .. } => {
                        let Some(type_info) = member.type_info.as_ref() else {
                            return Ok(None);
                        };
                        format!(
                            "```al\n{}: {}\n```\n*({})*",
                            member.name,
                            resolution::format_type_detail(
                                &type_info.type_name,
                                type_info.type_subtype.as_deref()
                            ),
                            scope
                        )
                    }
                    ResolvedMemberKind::Procedure {
                        signature,
                        documentation,
                        ..
                    } => {
                        let mut content = format!("```al\nprocedure {}\n```", signature);
                        if let Some(doc) = documentation {
                            content.push_str("\n\n");
                            content.push_str(&resolution::format_xml_doc(&doc));
                        }
                        content
                    }
                    ResolvedMemberKind::BuiltinMethod {
                        ref signature,
                        ref documentation,
                        ..
                    } => {
                        let overloads = resolution::resolve_builtin_overloads(
                            workspace, uri, &receiver, &name,
                        )?;
                        if overloads.len() > 1 {
                            let mut content = String::new();
                            for (i, overload) in overloads.iter().enumerate() {
                                if let ResolvedMemberKind::BuiltinMethod {
                                    signature: ref sig,
                                    documentation: ref doc,
                                    ..
                                } = overload.kind
                                {
                                    if i > 0 {
                                        content.push_str("\n\n---\n\n");
                                    }
                                    content.push_str(&format!("```al\n{}\n```", sig));
                                    if let Some(d) = doc {
                                        content.push_str("\n\n");
                                        content.push_str(d);
                                    }
                                }
                            }
                            content.push_str(&format!(
                                "\n\n*({} overload{})*",
                                overloads.len(),
                                if overloads.len() == 1 { "" } else { "s" }
                            ));
                            content
                        } else {
                            let typed = if receiver.type_name.is_identifier("Record")
                                && al_syntax::binding::takes_field_argument(&name, 0)
                                && arguments.is_some_and(|count| count > 1)
                            {
                                let site = super::call_context::CallContext::new(
                                    workspace, uri, text, tree, position,
                                );
                                let builtins = super::signature::builtin_types(workspace)?;
                                record_call_label(&site, node, &builtins)
                            } else {
                                None
                            };
                            let signature = typed.as_deref().unwrap_or(signature);
                            let mut content = format!("```al\n{}\n```", signature);
                            if let Some(doc) = documentation {
                                content.push_str("\n\n");
                                content.push_str(doc);
                            }
                            content
                        }
                    }
                    ResolvedMemberKind::Field { .. } => {
                        let Some(type_info) = member.type_info.as_ref() else {
                            return Ok(None);
                        };
                        format_field_hover(&member.name, type_info)
                    }
                    ResolvedMemberKind::EnumValue { .. } => {
                        let Some(type_info) = member.type_info.as_ref() else {
                            return Ok(None);
                        };
                        format!(
                            "```al\n{}\n```\n*(enum value of {})*",
                            member.name,
                            type_info.type_subtype.as_deref().unwrap_or("Enum")
                        )
                    }
                };
                return Ok(Some(HoverResult {
                    contents: value,
                    range: Some(node_range),
                }));
            }
            // An unavailable or ambiguous member cannot bind to a bare
            // function of the same name. Data item sources can still refer
            // to a declaration in the current object.
            if !local_source && object_scope.is_none() {
                return Ok(None);
            }
        }
        None => {}
    }

    // Codeunit::Foo and Database::Foo identify objects by kind even before
    // the compiler catalogue has loaded the corresponding static classes.
    if let Some(keyword) = object_scope {
        return Ok(resolution::workspace_objects::declared_object(
            workspace, uri, clean_name, &keyword, None,
        )
        .map(object_hover));
    }

    // An enum value's own header shows the value, before the object-name
    // stage reaches a page or table of the same name.
    if let Some((name, object)) = super::definition::enum_value_header_at(node) {
        let object_name = object
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(source).ok())
            .map(|n| al_syntax::clean_identifier(n).as_str().to_owned())
            .unwrap_or_else(|| "Enum".to_owned());
        let value_name = al_syntax::clean_identifier(name.utf8_text(source).unwrap_or(""));
        return Ok(Some(HoverResult {
            contents: format!(
                "```al\n{}\n```\n*(enum value of {})*",
                value_name.as_str(),
                object_name
            ),
            range: Some(node_range),
        }));
    }

    if !call.is_explicit() {
        if let Some(proc_info) = al_syntax::find_procedure_at(tree, text, position.into()) {
            if proc_info.name.is_identifier(clean_name) && !al_syntax::binding::in_code(node) {
                let mut content = format_procedure_hover(&proc_info);
                if let Some(doc) =
                    resolution::extract_doc_comment(text, proc_info.range.start_point.row)
                {
                    content.push_str("\n\n");
                    content.push_str(&resolution::format_xml_doc(&doc));
                }
                return Ok(Some(HoverResult {
                    contents: content,
                    range: Some(node_range),
                }));
            }

            for param in &proc_info.parameters {
                if param.name.is_identifier(clean_name) {
                    let content = format!("```al\n{}\n```\n*(parameter)*", param);
                    return Ok(Some(HoverResult {
                        contents: content,
                        range: Some(node_range),
                    }));
                }
            }

            // Cursor inside a `parameter` node (e.g. on the type identifier
            // `Integer` of `A: Integer`). Walk up to the parameter ancestor and
            // look up the corresponding ParameterInfo by name.
            let mut anc = Some(node);
            while let Some(n) = anc {
                if n.kind() == "parameter" {
                    if let Some(name_node) = n.child_by_field_name("name") {
                        if let Ok(name_text) = name_node.utf8_text(source) {
                            let pname = al_syntax::clean_identifier(name_text);
                            let pname = pname.as_str();
                            for param in &proc_info.parameters {
                                if param.name.is_identifier(pname) {
                                    let content = format!("```al\n{}\n```\n*(parameter)*", param);
                                    return Ok(Some(HoverResult {
                                        contents: content,
                                        range: Some(node_range),
                                    }));
                                }
                            }
                        }
                    }
                    break;
                }
                anc = n.parent();
            }
        }

        if let Some(decl) = resolver.resolve_type(clean_name, position.into()) {
            let label = super::scope_label(&decl.scope);
            let var_prefix = if decl.is_var { "var " } else { "" };
            let ty = resolution::type_text::variable_type_detail(&decl);
            let name = super::completions::quoted_name(&decl.name);
            let content = format!("```al\n{var_prefix}{name}: {ty}\n```\n*({label})*");

            return Ok(Some(HoverResult {
                contents: content,
                range: Some(node_range),
            }));
        }
    }

    // An unqualified call to another procedure of the same object:
    // `SetLoyaltyTier(Cust, 'GOLD');`. Only the enclosing procedure was
    // compared, so the call showed nothing while `definition` found it.
    let Ok(local) =
        super::definition::find_same_file_procedure_decl(tree, source, clean_name, node, arguments)
    else {
        return Ok(None);
    };
    if let Some(decl) = local {
        let at: Position = al_syntax::ts_range_to_syntax(&decl, source).start.into();
        if let Some(proc_info) = al_syntax::find_procedure_at(tree, text, at.into()) {
            let mut content = format_procedure_hover(&proc_info);
            if let Some(doc) =
                resolution::extract_doc_comment(text, proc_info.range.start_point.row)
            {
                content.push_str("\n\n");
                content.push_str(&resolution::format_xml_doc(&doc));
            }
            return Ok(Some(HoverResult {
                contents: content,
                range: Some(node_range),
            }));
        }
    }

    // Own fields follow locals and procedures, as in definition_at.
    if let Some(object) = super::definition::enclosing_record_object(node) {
        if let Some((ty, _)) = resolution::find_field_under(text, object, clean_name) {
            return Ok(Some(HoverResult {
                contents: format_field_hover(clean_name, &ty),
                range: Some(node_range),
            }));
        }
    }

    if let Some(entry) = workspace.symbols.find_by_name(clean_name) {
        let content = format_symbol_hover(&entry);
        return Ok(Some(HoverResult {
            contents: content,
            range: Some(node_range),
        }));
    }

    let types = super::signature::builtin_types(workspace)?;
    let target = resolution::target_for(workspace, uri);
    let mut functions = resolution::globals::functions(&types, target)
        .filter(|function| function.name().is_identifier(clean_name));
    if let Some(first) = functions.next() {
        let mut content = format!("```al\n{}\n```", first.signature());
        for function in functions {
            content.push_str(&format!("\n\n```al\n{}\n```", function.signature()));
        }
        if let Some(builtin) = first.docs() {
            if !builtin.description.is_empty() {
                content.push_str("\n\n");
                content.push_str(&builtin.description);
            }
            if !builtin.parameters.is_empty() {
                content.push_str("\n\n**Parameters:**");
                for param in &builtin.parameters {
                    let req = if param.required { "" } else { " *(optional)*" };
                    content.push_str(&format!(
                        "\n- `{}`: {} — {}{}",
                        param.name, param.r#type, param.description, req
                    ));
                }
            }
            if let Some(ret) = &builtin.return_type {
                content.push_str(&format!("\n\n**Returns:** `{}`", ret));
            }
            content.push_str(&format!("\n\n*(built-in — {})*", builtin.category));
        }
        return Ok(Some(HoverResult {
            contents: content,
            range: Some(node_range),
        }));
    }

    {
        let cache = workspace
            .semantic_cache
            .read()
            .map_err(|_| WorkspaceStateError::Poisoned {
                component: "semantic_cache",
            })?;
        if let Some(bt) = cache
            .get_type(clean_name)
            .or_else(|| cache.get_type(&format!("{clean_name}Class")))
        {
            let methods_list: Vec<String> = bt
                .methods
                .iter()
                .take(10)
                .map(|m| format!("- `{}`", format_builtin_method(m)))
                .collect();
            let methods_str = if methods_list.is_empty() {
                String::new()
            } else {
                format!("\n\n**Methods:**\n{}", methods_list.join("\n"))
            };
            let content = format!("```al\n{}\n```\n*(built-in type)*{}", bt.name, methods_str);
            return Ok(Some(HoverResult {
                contents: content,
                range: Some(node_range),
            }));
        }
    }

    // The declaration named `clean_name`, not the file's first object: a
    // file can declare a table and then a codeunit. `object_info_named`
    // returns an owned copy, so no shard lock is held across the format!.
    let file_path = workspace.file_index.object_path(clean_name);
    if let Some(file_path) = file_path {
        if let Some(info) = workspace
            .file_index
            .object_info_named(&file_path, clean_name, None)
        {
            let content = format_workspace_object(&info);
            return Ok(Some(HoverResult {
                contents: content,
                range: Some(node_range),
            }));
        }
    }

    Ok(None)
}

/// The method hover is before the arguments. Ask signature help at the last
/// argument of this exact suffix, without scanning into a neighbouring call.
fn record_call_label(
    site: &super::call_context::CallContext<'_>,
    node: tree_sitter::Node<'_>,
    builtins: &[al_semantic::BuiltinType],
) -> Option<String> {
    let suffix = al_syntax::binding::outermost_name(node).parent()?;
    let args = suffix.child_by_field_name("call")?;
    let mut call = al_syntax::context::call_site_from_arguments(args, site.text)?;
    let mut cursor = args.walk();
    let mut values = super::call_context::argument_expressions(args, &mut cursor);
    // Field lookup compares names as text. Only unwrap expression nodes
    // spanning one identifier: L.Blocked must not match the field "L.Blocked".
    let first = values.next()?;
    let mut field = first;
    while !al_syntax::binding::is_identifier_occurrence(field) {
        field = field.named_child(0)?;
        if field.byte_range() != first.byte_range() {
            return None;
        }
    }
    call.first_argument = &site.text[field.byte_range()];
    call.active_parameter = values.count() as u32;
    let help = super::signature::help_at(site, &call, Some(builtins))?;
    // A table procedure can also match. Keep the original hover in that case.
    let [only] = help.signatures.as_slice() else {
        return None;
    };
    only.parameters.get(call.active_parameter as usize)?;
    only.label.strip_prefix("Record.").map(str::to_owned)
}

/// This is the single code path for all entry points (LSP and daemon).
/// SemanticBridge already enforces a 30s internal timeout — no outer wrapper needed.
pub async fn hover_full(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<HoverResult>, HoverError> {
    match lookup(workspace, uri, position)? {
        Lookup::Known(info) => return Ok(Some(info)),
        Lookup::Text => return Ok(None),
        Lookup::Unresolved => {}
    }

    // Local variables, workspace objects and package members never wait for
    // compiler startup. A missing catalog is useful only after a native miss.
    let needs_catalog = workspace.builtins.read().map_or(true, |v| v.is_empty());
    if needs_catalog {
        al_workspace::ensure_builtins_loaded(workspace).await?;
        if workspace.builtins.read().is_ok_and(|v| !v.is_empty()) {
            if let Some(info) = hover_native(workspace, uri, position)? {
                return Ok(Some(info));
            }
        }
    }
    let Some(guard) = al_workspace::get_or_init_bridge(workspace).await else {
        return Ok(None);
    };
    let Some(bridge) = guard.as_ref() else {
        return Ok(None);
    };
    let bridge_generation = bridge.generation();
    let Ok(path) = uri.to_file_path() else {
        return Ok(None);
    };
    // The bridge uses the same zero-based coordinates as LSP.
    let pos = (position.line, position.character);
    // Inside its project the file is looked up in the project compilation, so
    // objects from other project files are known.
    let project = al_workspace::semantic_project_context(workspace, &path).await;
    // Open-document text takes precedence over on-disk content.
    let unsaved_text = workspace.documents.get_text_arc(uri);
    let configured_package_cache = workspace.config.read().await.package_cache_path.clone();
    let package_cache = match configured_package_cache {
        Some(path) => Some(path),
        None => workspace
            .project
            .read()
            .await
            .as_ref()
            .map(|project| project.packages_dir.clone()),
    };
    let info = match bridge
        .type_at_with_package_cache(
            &path,
            pos,
            unsaved_text.as_ref().map(|text| text.as_str()),
            package_cache.as_deref(),
            project.as_ref(),
        )
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(None),
        // Another bridge call, such as a project analysis, holds the bridge:
        // answer without it.
        Err(error) if error.is_temporarily_unavailable() => return Ok(None),
        Err(e) => {
            tracing::debug!(error = %e, "hover_full: bridge error");
            let restart = al_workspace::restart_can_help(&e);
            drop(guard);
            if restart {
                if let Err(restart_error) =
                    al_workspace::restart_bridge_if_current(workspace, bridge_generation).await
                {
                    tracing::warn!(error = %restart_error, "hover_full: bridge restart failed");
                }
            }
            return Err(HoverError::Bridge(e));
        }
    };
    let mut contents = format!(
        "```al\n{}\n```\n*({} — CodeAnalysis)*",
        info.name, info.kind
    );
    if let Some(doc) = &info.documentation {
        contents.push_str("\n\n");
        contents.push_str(&resolution::format_xml_doc(doc));
    }
    Ok(Some(HoverResult {
        contents,
        range: None,
    }))
}

fn format_procedure_hover(proc: &al_syntax::ProcedureInfo) -> String {
    let local = if proc.is_local { "local " } else { "" };
    let params: Vec<String> = proc.parameters.iter().map(|p| p.to_string()).collect();
    let params_str = params.join("; ");
    let return_str = proc
        .return_type
        .as_ref()
        .map(|r| format!(": {}", r))
        .unwrap_or_default();
    format!(
        "```al\n{}procedure {}({}){}\n```",
        local, proc.name, params_str, return_str
    )
}

fn format_field_hover(name: &str, ty: &resolution::ResolvedType) -> String {
    format!(
        "```al\n{}: {}\n```\n*(field)*",
        name,
        resolution::format_type_detail(&ty.type_name, ty.type_subtype.as_deref())
    )
}

fn format_workspace_object(info: &al_source::file_index::CachedObjectInfo) -> String {
    format!(
        "```al\n{} {} \"{}\"\n```\n*(workspace)*",
        info.kind,
        info.id.map_or(String::new(), |id| id.to_string()),
        al_project::scaffold::al_escape_name(&info.name)
    )
}

fn format_symbol_hover(entry: &al_symbols::SymbolEntry) -> String {
    let mut lines = Vec::new();
    let id_str = if entry.id != 0 {
        format!(" {}", entry.id)
    } else {
        String::new()
    };
    lines.push(format!(
        "```al\n{}{} \"{}\"\n```",
        entry.kind,
        id_str,
        al_project::scaffold::al_escape_name(&entry.name)
    ));
    lines.push(format!("*({} package)*", entry.package));
    if !entry.fields.is_empty() {
        lines.push(format!("\n**Fields:** {}", entry.fields.len()));
    }
    if !entry.methods.is_empty() {
        let method_names: Vec<&str> = entry
            .methods
            .iter()
            .filter(|m| !m.is_local)
            .take(8)
            .map(|m| m.name.as_str())
            .collect();
        if !method_names.is_empty() {
            lines.push(format!("\n**Methods:** {}", method_names.join(", ")));
        }
    }
    if !entry.enum_values.is_empty() {
        let values: Vec<&str> = entry
            .enum_values
            .iter()
            .take(10)
            .map(|v| v.name.as_str())
            .collect();
        lines.push(format!("\n**Values:** {}", values.join(", ")));
    }
    lines.join("\n")
}

fn format_builtin_method(method: &al_semantic::BuiltinMethod) -> String {
    crate::resolution::format_builtin_signature(method)
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::ProcedureInfo;

    use crate::queries::Position;
    use al_workspace::Workspace;
    use url::Url;

    fn hover(workspace: &Workspace, uri: &Url, position: Position) -> Option<HoverResult> {
        super::hover_native(workspace, uri, position).unwrap()
    }

    async fn hover_full(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
    ) -> Option<HoverResult> {
        super::hover_full(workspace, uri, position).await.unwrap()
    }

    fn open_doc(ws: &Workspace, src: &str) -> Url {
        let uri = Url::parse("file:///tmp/hover-test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        uri
    }

    fn record_hover(body: &str, procedures: &str) -> Option<HoverResult> {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/ledger.al".into(),
            format!(
                r#"table 50111 Ledger
{{
    fields
    {{
        field(1; "No."; Code[20]) {{ }}
        field(2; Name; Text[100]) {{ }}
        field(3; Blocked; Boolean) {{ }}
        field(4; "L.Blocked"; Text[100]) {{ }}
    }}
    {procedures}
}}"#
            ),
        );
        let types = serde_json::from_str(r#"[{"name":"TableClass","methods":[
            {"name":"Validate","documentation":"<summary>Checks the field.</summary>",
             "parameters":[{"name":"Field","typeName":"Joker"},{"name":"NewValue","typeName":"Joker"}]},
            {"name":"SetRange","parameters":[{"name":"Field","typeName":"Joker"},
             {"name":"FromValue","typeName":"Joker"},{"name":"ToValue","typeName":"Joker"}]},
            {"name":"Find","returnType":"Boolean"}
        ]}]"#).unwrap();
        al_workspace::set_builtins(&ws, types, "fixture");
        let src = format!("codeunit 50112 C\n{{\n    procedure RunIt(L: Record Ledger; Enabled: Boolean; CaptionText: Text)\n    begin\n{body}\n    end;\n}}");
        let (prefix, _) = src.split_once('|').unwrap();
        let position = Position {
            line: prefix.matches('\n').count() as u32,
            character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let uri = open_doc(&ws, &src.replace('|', ""));
        hover(&ws, &uri, position)
    }

    #[test]
    fn record_hover_uses_the_hovered_calls_field_and_keeps_docs() {
        for (args, ty) in [
            ("Blocked, Enabled", "Boolean"),
            ("Name, CaptionText", "Text[100]"),
            (r#""No.", 'ABC'"#, "Code[20]"),
            (r#""L.Blocked", CaptionText"#, "Text[100]"),
        ] {
            let tip = record_hover(&format!("L.V|alidate({args});"), "").unwrap();
            assert_eq!(
                tip.contents,
                format!("```al\nValidate(Field: {ty}; NewValue: {ty})\n```\n\nChecks the field.")
            );
            let range = tip.range.unwrap();
            assert_eq!((range.start.character, range.end.character), (2, 10));
            let body = format!(
                "L.Validate(Name, CaptionText); L.SetR|ange({args}); L.Validate(Blocked, Enabled);"
            );
            let tip = record_hover(&body, "").unwrap();
            assert!(
                tip.contents.contains(&format!(
                    "SetRange(Field: {ty}; FromValue: {ty}; ToValue: {ty})"
                )),
                "{}",
                tip.contents
            );
        }
    }

    #[test]
    fn record_hover_does_not_infer_from_other_calls_or_the_value() {
        for body in [
            "L.Validate(Blocked, Enabled); L.V|alidate(Missing, Enabled); L.Validate(Name, CaptionText);",
            "L.V|alidate(L.Blocked, Enabled);",
            "L.V|alidate(Blocked);",
        ] {
            let tip = record_hover(body, "").unwrap();
            assert!(tip.contents.contains("Validate(Field: Joker; NewValue: Joker)"), "{}", tip.contents);
        }
        for body in ["L.V|alidate(Blocked, );", "L.V|alidate(Blocked, Enabled;"] {
            if let Some(tip) = record_hover(body, "") {
                assert!(!tip.contents.contains("Field: Boolean"), "{}", tip.contents);
            }
        }
        let tip = record_hover("L.F|ind(); L.Validate(Blocked, Enabled);", "").unwrap();
        assert!(tip.contents.contains("Find(): Boolean"));
    }

    #[test]
    fn record_hover_preserves_table_procedures() {
        let tip = record_hover(
            "L.V|alidate(Blocked, Enabled);",
            "procedure Validate(Flag: Boolean; Other: Boolean) begin end;",
        )
        .unwrap();
        assert!(
            tip.contents
                .contains("procedure Validate(Flag: Boolean; Other: Boolean)"),
            "{}",
            tip.contents
        );
        assert!(record_hover(
            "L.V|alidate(Blocked, Enabled);",
            "procedure Validate(A: Boolean; B: Boolean) begin end;\n    procedure Validate(A: Date; B: Date) begin end;",
        ).is_none());
    }

    const PARAM_FIXTURE: &str = "codeunit 50150 \"Test\"\n{\n    procedure Add(A: Integer; B: Integer): Integer\n    begin\n        exit(A + B);\n    end;\n}\n";

    /// `definition` found an unqualified call to a sibling procedure, hover
    /// showed nothing.
    #[test]
    fn table_field_hover_shows_the_full_header_even_after_an_incomplete_property() {
        for property in [
            "DataClassification = CustomerContent;",
            "dataclassification = ",
        ] {
            let ws = Workspace::new();
            let source = format!("table 50100 Demo\n{{\n    {property}\n    fields\n    {{\n        Field (12; \"No.\"; Code[20]) {{ }}\n    }}\n}}");
            let uri = open_doc(&ws, &source);
            let at = Position {
                line: 5,
                character: 21,
            };
            let found = hover(&ws, &uri, at).expect("field hover");
            assert!(
                found.contents.contains("field(12; \"No.\"; Code[20])"),
                "{}",
                found.contents
            );
            let range = found.range.unwrap();
            assert_eq!(range.start.character, 19);
            assert_eq!(range.end.character, 24);
            let location = crate::queries::definition::definition(&ws, &uri, at)
                .unwrap()
                .unwrap();
            assert_eq!(location[0].range, range);
        }
    }

    #[test]
    fn report_dataitem_hover_and_definition_resolve_its_header_instead_of_a_later_local() {
        let ws = Workspace::new();
        let src = r#"report 50100 Export
{
    dataset
    {
        dataitem (CustItem; Customer)
        {
            trigger OnAfterGetRecord()
            begin
                CustItem.FindFirst();
            end;
        }
    }
    local procedure Other(CustItem: Text)
    begin
        Message(CustItem);
    end;
}"#;
        let uri = open_doc(&ws, src);
        let at = Position {
            line: 8,
            character: 18,
        };
        let found = hover(&ws, &uri, at).expect("record variable hover");
        assert!(
            found.contents.contains("CustItem: Record \"Customer\""),
            "{}",
            found.contents
        );
        let locations = crate::queries::definition::definition(&ws, &uri, at)
            .unwrap()
            .unwrap();
        assert_eq!(
            locations[0].range,
            Range {
                start: Position {
                    line: 4,
                    character: 18
                },
                end: Position {
                    line: 4,
                    character: 26
                },
            }
        );
        let local = hover(
            &ws,
            &uri,
            Position {
                line: 14,
                character: 19,
            },
        )
        .unwrap();
        assert!(
            local.contents.contains("CustItem: Text"),
            "{}",
            local.contents
        );
    }

    #[test]
    fn hover_on_an_unqualified_call_to_a_sibling_procedure_shows_its_signature() {
        let ws = Workspace::new();
        let uri = open_doc(
            &ws,
            "codeunit 50101 \"Loyalty Mgt\"\n{\n    procedure SetLoyaltyTier(Tier: Code[10])\n    begin\n    end;\n\n    procedure Run()\n    begin\n        SetLoyaltyTier('GOLD');\n    end;\n}\n",
        );
        // Line 8 is `        SetLoyaltyTier('GOLD');`.
        let r = hover(
            &ws,
            &uri,
            Position {
                line: 8,
                character: 12,
            },
        )
        .expect("hover on a sibling call");
        assert!(r.contents.contains("SetLoyaltyTier"), "{}", r.contents);
        assert!(r.contents.contains("Tier: Code[10]"), "{}", r.contents);
    }

    #[test]
    fn hover_on_parameter_name_returns_parameter_info() {
        let ws = Workspace::new();
        let uri = open_doc(&ws, PARAM_FIXTURE);
        let r = hover(
            &ws,
            &uri,
            Position {
                line: 2,
                character: 18,
            },
        )
        .expect("hover on parameter name should return a result");
        assert!(r.contents.contains("A: Integer"), "got: {:?}", r.contents);
        assert!(r.contents.contains("(parameter)"));
    }

    #[test]
    fn hover_on_parameter_type_returns_parameter_info() {
        let ws = Workspace::new();
        let uri = open_doc(&ws, PARAM_FIXTURE);
        let r = hover(
            &ws,
            &uri,
            Position {
                line: 2,
                character: 22,
            },
        )
        .expect("hover on parameter type identifier should return a result");
        assert!(r.contents.contains("A: Integer"), "got: {:?}", r.contents);
        assert!(r.contents.contains("(parameter)"));
    }

    #[test]
    fn hover_on_unknown_identifier_returns_none() {
        let ws = Workspace::new();
        let src = "codeunit 50150 \"Test\"\n{\n    procedure Foo()\n    begin\n        TotallyUnknownThing;\n    end;\n}\n";
        let uri = open_doc(&ws, src);
        let r = hover(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 12,
            },
        );
        assert!(
            r.is_none(),
            "expected None for unknown identifier, got {:?}",
            r
        );
    }

    #[test]
    fn test_format_procedure_hover_simple() {
        let proc = ProcedureInfo {
            name: "DoSomething".to_string(),
            range: tree_sitter::Range {
                start_byte: 0,
                end_byte: 0,
                start_point: tree_sitter::Point { row: 0, column: 0 },
                end_point: tree_sitter::Point { row: 0, column: 0 },
            },
            parameters: vec![],
            return_type: None,
            is_local: false,
        };
        let result = format_procedure_hover(&proc);
        assert!(result.contains("procedure DoSomething()"));
        assert!(!result.contains("local"));
    }

    #[test]
    fn test_format_procedure_hover_with_params_and_return() {
        let proc = ProcedureInfo {
            name: "Calculate".to_string(),
            range: tree_sitter::Range {
                start_byte: 0,
                end_byte: 0,
                start_point: tree_sitter::Point { row: 0, column: 0 },
                end_point: tree_sitter::Point { row: 0, column: 0 },
            },
            parameters: vec![
                al_syntax::ParameterInfo {
                    name: "Input".to_string(),
                    type_name: "Integer".to_string(),
                    is_var: false,
                },
                al_syntax::ParameterInfo {
                    name: "Result".to_string(),
                    type_name: "Decimal".to_string(),
                    is_var: true,
                },
            ],
            return_type: Some("Boolean".to_string()),
            is_local: true,
        };
        let result = format_procedure_hover(&proc);
        assert!(result.contains("local procedure Calculate"));
        assert!(result.contains("Input: Integer"));
        assert!(result.contains("var Result: Decimal"));
        assert!(result.contains(": Boolean"));
    }

    #[test]
    fn test_format_symbol_hover() {
        let entry = al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            methods: vec![al_symbols::MethodSymbol {
                name: "GetBalance".to_string(),
                parameters: vec![],
                return_type: Some("Decimal".to_string()),
                attributes: vec![],
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            fields: vec![al_symbols::FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        };
        let result = format_symbol_hover(&entry);
        assert!(result.contains("Table"));
        assert!(result.contains("18"));
        assert!(result.contains("Customer"));
        assert!(result.contains("Base Application"));
        assert!(result.contains("Fields:"));
        assert!(result.contains("GetBalance"));
    }

    #[test]
    fn test_format_builtin_method() {
        let method = al_semantic::BuiltinMethod {
            is_static: false,
            on_prem_only: false,
            deprecated_since: None,
            name: "CopyStr".to_string(),
            parameters: vec![
                al_semantic::MethodParameter {
                    name: "String".to_string(),
                    type_name: "Text".to_string(),
                    is_var: false,
                    ..Default::default()
                },
                al_semantic::MethodParameter {
                    name: "Position".to_string(),
                    type_name: "Integer".to_string(),
                    is_var: false,
                    ..Default::default()
                },
            ],
            return_type: Some("Text".to_string()),
            documentation: "Copies a substring.".to_string(),
        };
        let result = format_builtin_method(&method);
        assert_eq!(result, "CopyStr(String: Text; Position: Integer): Text");
    }

    fn table_entry() -> al_symbols::SymbolEntry {
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            methods: vec![
                al_symbols::MethodSymbol {
                    name: "PublicMethod".to_string(),
                    parameters: vec![],
                    return_type: None,
                    attributes: vec![],
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                },
                al_symbols::MethodSymbol {
                    name: "SecretLocalMethod".to_string(),
                    parameters: vec![],
                    return_type: None,
                    attributes: vec![],
                    is_local: true,
                    is_internal: false,
                    is_protected: false,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn format_symbol_hover_filters_out_local_methods() {
        let entry = table_entry();
        let result = format_symbol_hover(&entry);
        assert!(
            result.contains("PublicMethod"),
            "public method should be shown: {result:?}"
        );
        assert!(
            !result.contains("SecretLocalMethod"),
            "local method must be filtered out: {result:?}"
        );
    }

    #[test]
    fn format_symbol_hover_renders_enum_values() {
        let entry = al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Enum,
            id: 50100,
            name: "Color".to_string(),
            package: "MyApp".to_string(),
            enum_values: vec![
                al_symbols::EnumValueSymbol {
                    is_obsolete: false,
                    name: "Red".to_string(),
                    ordinal: 0,
                },
                al_symbols::EnumValueSymbol {
                    is_obsolete: false,
                    name: "Green".to_string(),
                    ordinal: 1,
                },
            ],
            ..Default::default()
        };
        let result = format_symbol_hover(&entry);
        assert!(result.contains("Enum"), "got: {result:?}");
        assert!(result.contains("50100"), "got: {result:?}");
        assert!(result.contains("**Values:** Red, Green"), "got: {result:?}");
    }

    #[test]
    fn format_symbol_hover_omits_id_when_zero() {
        let mut entry = table_entry();
        entry.id = 0;
        let result = format_symbol_hover(&entry);
        assert!(
            result.contains("Table \"Customer\""),
            "id 0 should be omitted: {result:?}"
        );
        assert!(
            !result.contains("Table 0"),
            "id 0 must not render a literal 0: {result:?}"
        );
    }

    #[test]
    fn hover_resolves_package_symbol_from_index() {
        let ws = Workspace::new();
        let src = "codeunit 50150 \"Test\"\n{\n    procedure Foo()\n    var\n        C: Record Customer;\n    begin\n        C.Init();\n    end;\n}\n";
        let uri = open_doc(&ws, src);
        ws.symbols.add_entries(std::slice::from_ref(&table_entry()));

        let r = hover(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 18,
            },
        )
        .expect("hover on a known package symbol should resolve");
        assert!(r.contents.contains("Customer"), "got: {:?}", r.contents);
        assert!(
            r.contents.contains("Base Application package"),
            "got: {:?}",
            r.contents
        );
        assert!(r.range.is_some());
    }

    /// `Customer: Record Customer`: the type name is also the variable name.
    /// Hover on the type showed the variable, hover on the variable keeps doing so.
    #[test]
    fn hover_on_the_record_type_shows_the_table_when_the_variable_has_its_name() {
        let ws = Workspace::new();
        let src = "codeunit 50150 \"Test\"\n{\n    procedure Foo()\n    var\n        Customer: Record Customer;\n    begin\n        Customer.Init();\n    end;\n}\n";
        let uri = open_doc(&ws, src);
        ws.symbols.add_entries(std::slice::from_ref(&table_entry()));

        let on_type = hover(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 28,
            },
        )
        .expect("hover on the record type should resolve");
        assert!(
            on_type.contents.contains("Base Application package"),
            "got: {:?}",
            on_type.contents
        );
        let on_variable = hover(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 10,
            },
        )
        .expect("hover on the variable should resolve");
        assert!(
            on_variable.contents.contains("(local variable)"),
            "got: {:?}",
            on_variable.contents
        );
    }

    #[test]
    fn hover_resolves_builtin_global_function() {
        // Guard: this path only exists if the static language data ships the
        // function. If "Message" ever stops loading, this test is meaningless,
        // so assert the precondition explicitly.
        let builtin = al_syntax::language_data::builtin_function_by_name("Message")
            .expect("Message builtin should be present in language data");

        let ws = Workspace::new();
        let src = "codeunit 50150 \"Test\"\n{\n    procedure Foo()\n    begin\n        Message('hi');\n    end;\n}\n";
        let uri = open_doc(&ws, src);

        let r = hover(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 10,
            },
        )
        .expect("hover on a built-in global function should resolve");
        assert!(
            r.contents.contains(&builtin.signature),
            "expected signature {:?} in {:?}",
            builtin.signature,
            r.contents
        );
        assert!(
            r.contents.contains("(built-in"),
            "expected built-in marker, got: {:?}",
            r.contents
        );
    }

    #[test]
    fn qualified_variable_hover_preserves_namespace_and_doubled_quotes() {
        let ws = Workspace::new();
        for subtype in [
            r#"Dispatch.Live."Print. ""Slip""""#,
            r#""Dispatch.Live.Print""#,
            r#""Print. ""Slip""""#,
        ] {
            let src = format!(
                "codeunit 50150 Demo {{ procedure Test() var Printer: Codeunit {subtype};\nbegin Printer.CopyNo(); end; }}"
            );
            let uri = open_doc(&ws, &src);
            let card = hover(
                &ws,
                &uri,
                Position {
                    line: 1,
                    character: 8,
                },
            )
            .unwrap();
            assert!(
                card.contents
                    .contains(&format!("Printer: Codeunit {subtype}")),
                "{}",
                card.contents
            );
        }
    }

    #[test]
    fn hover_resolves_local_variable_declaration() {
        let ws = Workspace::new();
        let src = "codeunit 50150 \"Test\"\n{\n    procedure Foo()\n    var\n        Counter: Integer;\n    begin\n        Counter := 1;\n    end;\n}\n";
        let uri = open_doc(&ws, src);

        let r = hover(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 8,
            },
        )
        .expect("hover on a declared local variable should resolve");
        assert!(
            r.contents.contains("Counter: Integer"),
            "got: {:?}",
            r.contents
        );
    }

    #[test]
    fn object_scope_hover_distinguishes_same_named_objects_from_members() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/tmp/Tools.al".into(),
            r#"table 50161 "Job Tools" {} codeunit 50160 "Job Tools" {}"#.into(),
        );
        let src = r#"codeunit 50150 Caller {
    procedure Run()
    begin
        Message('%1', Codeunit::"Job Tools");
        Message('%1', Database::"Job Tools");
        Message('%1', Page::"Job Tools");
    end;
}"#;
        let uri = open_doc(&ws, src);
        let at = |line: u32| {
            let character = src
                .lines()
                .nth(line as usize)
                .unwrap()
                .find("Job Tools")
                .unwrap() as u32;
            hover(&ws, &uri, Position { line, character })
        };
        assert!(at(3).unwrap().contents.contains("codeunit 50160"));
        assert!(at(4).unwrap().contents.contains("table 50161"));
        assert!(at(5).is_none(), "Page must not bind to either object");
    }

    /// The hovered object is the second one its file declares; the card
    /// showed the file's first object, a table, instead.
    #[test]
    fn hover_on_a_workspace_object_shows_that_object_not_its_file_s_first() {
        let ws = Workspace::new();
        let helper_src = "table 50161 \"Helper Buffer\"\n{\n}\n\ncodeunit 50160 \"MyHelper\"\n{\n    procedure Run() begin end;\n}\n";
        ws.file_index.add_file(
            std::path::PathBuf::from("/tmp/MyHelper.al"),
            helper_src.to_string(),
        );

        let src = "codeunit 50150 \"Caller\"\n{\n    var\n        H: Codeunit \"MyHelper\";\n}\n";
        let uri = open_doc(&ws, src);

        let r = hover(
            &ws,
            &uri,
            Position {
                line: 3,
                character: 22,
            },
        )
        .expect("hover on a workspace object should resolve via the file index");
        assert!(
            r.contents.contains("codeunit 50160 \"MyHelper\""),
            "got: {:?}",
            r.contents
        );
        assert!(
            !r.contents.contains("Helper Buffer"),
            "got: {:?}",
            r.contents
        );
    }

    #[test]
    fn hover_resolves_workspace_object_from_file_index() {
        let ws = Workspace::new();
        let helper_src = "codeunit 50160 \"MyHelper\"\n{\n    procedure Run() begin end;\n}\n";
        ws.file_index.add_file(
            std::path::PathBuf::from("/tmp/MyHelper.al"),
            helper_src.to_string(),
        );

        let src = "codeunit 50150 \"Caller\"\n{\n    var\n        H: Codeunit \"MyHelper\";\n}\n";
        let uri = open_doc(&ws, src);

        let r = hover(
            &ws,
            &uri,
            Position {
                line: 3,
                character: 22,
            },
        )
        .expect("hover on a workspace object should resolve via the file index");
        assert!(r.contents.contains("MyHelper"), "got: {:?}", r.contents);
        assert!(
            r.contents.contains("(workspace)"),
            "expected workspace marker, got: {:?}",
            r.contents
        );
    }

    #[test]
    fn hover_on_empty_document_returns_none() {
        let ws = Workspace::new();
        let uri = open_doc(&ws, "");
        let r = hover(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(
            r.is_none(),
            "empty document should yield no hover, got {r:?}"
        );
    }

    #[tokio::test]
    async fn text_and_local_hover_do_not_wait_for_the_compiler() {
        let ws = Workspace::new();
        let src = "codeunit 50100 HoverTest\n{\n    /// <summary>Total</summary>\n    procedure Run()\n    var\n        Total: Integer;\n    begin\n        Total := 2;\n        Message('Total'); // Total\n        /* Total */\n    end;\n}";
        let uri = open_doc(&ws, src);
        // Any attempt to enter get_or_init_bridge would need this lock.
        let _held = ws.config.write().await;
        for (line, character, is_local) in [
            (2, 20, false),
            (7, 10, true),
            (8, 19, false),
            (8, 30, false),
            (9, 13, false),
        ] {
            let info = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                hover_full(&ws, &uri, Position { line, character }),
            )
            .await
            .expect("hover tried to use the compiler");
            assert_eq!(info.is_some(), is_local, "line {line}: {info:?}");
        }
    }

    #[tokio::test]
    async fn hover_full_returns_native_result_without_bridge() {
        let ws = Workspace::new();
        let uri = open_doc(&ws, PARAM_FIXTURE);
        let r = hover_full(
            &ws,
            &uri,
            Position {
                line: 2,
                character: 18,
            },
        )
        .await
        .expect("hover_full should return the native hover result");
        assert!(r.contents.contains("A: Integer"), "got: {:?}", r.contents);
    }
}
