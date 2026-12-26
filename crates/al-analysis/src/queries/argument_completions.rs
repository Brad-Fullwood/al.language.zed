//! Completion at an AL call argument or assignment. Field designators bind
//! against the record. Value arguments narrow when the overloads agree.

use al_syntax::IdentifierText;
use al_workspace::{Workspace, WorkspaceStateError};
use url::Url;

use super::completions::{from_lsp_completion, needs_quoting, CompletionEntry, CompletionKind};
use super::{property_completions, signature, Position};
use crate::resolution::{self, ResolvedType};

type Items = Result<Option<Vec<CompletionEntry>>, WorkspaceStateError>;

pub(super) fn argument_items(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    position: Position,
) -> Items {
    let Some(prefix) = al_syntax::context::prefix_at(text, position.line, position.character)
    else {
        return Ok(None);
    };
    if let Some(target) = resolution::access_path::assignment_target(prefix) {
        let Some((source, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri)
        else {
            return Ok(None);
        };
        if let Some(expected) =
            resolution::resolve_expression_type(workspace, uri, &source, &tree, target, position)?
        {
            let resolver = al_syntax::TypeResolver::new(&tree, &source);
            return typed_values(workspace, &resolver, position, expected, false);
        }
        return Ok(None);
    }
    let Some(call) = al_syntax::context::call_site(prefix) else {
        return Ok(None);
    };
    // In a compound expression the expected type applies to the whole
    // expression, not necessarily the operand being typed.
    let current = call.current_argument;
    let quoted = al_syntax::context::open_identifier_start(current) == Some(0);
    if !quoted && !current.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Ok(None);
    }
    let Some((source, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(None);
    };
    let resolver = al_syntax::TypeResolver::new(&tree, &source);
    let method = call.name.unquote_identifier();
    let index = call.active_parameter;
    let field_arg = al_syntax::binding::takes_field_argument(&method, index);
    let field_value = match method.to_ascii_lowercase().as_str() {
        "setrange" => index == 1 || index == 2,
        "testfield" | "validate" | "modifyall" => index == 1,
        _ => false,
    };

    if field_arg || field_value {
        let expression = signature::receiver_expression(&call);
        let receiver = if let Some(expression) = expression {
            resolution::resolve_expression_type(
                workspace,
                uri,
                &source,
                &tree,
                &expression,
                position,
            )?
        } else if !call.before_name.ends_with('.') {
            resolver
                .resolve_type("Rec", position.into())
                .map(|decl| ResolvedType {
                    type_name: decl.type_name,
                    type_subtype: decl.type_subtype,
                })
        } else {
            None
        };
        if let Some(record) = receiver
            .filter(|r| r.type_name.eq_ignore_ascii_case("Record") && r.type_subtype.is_some())
        {
            let fields = resolution::completion::field_items(workspace, &record)?;
            if field_arg {
                return Ok(Some(fields.into_iter().map(from_lsp_completion).collect()));
            }
            if let Some(ty) = fields
                .iter()
                .find(|field| field.label.is_identifier(call.first_argument))
                .and_then(|field| field.detail.as_deref())
            {
                return value_items(workspace, &resolver, position, ty, false);
            }
        }
    }

    let Some(help) = signature::signature_help(workspace, uri, position)? else {
        return Ok(None);
    };
    let mut arguments = help
        .signatures
        .iter()
        .filter_map(|sig| sig.parameters.get(index as usize));
    let Some(expected) = arguments.next() else {
        return Ok(None);
    };
    if arguments.any(|arg| {
        arg.is_var != expected.is_var || !arg.type_name.eq_ignore_ascii_case(&expected.type_name)
    }) {
        return Ok(None);
    }
    value_items(
        workspace,
        &resolver,
        position,
        &expected.type_name,
        expected.is_var,
    )
}

fn quoted_name(name: &str) -> String {
    if needs_quoting(name) {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_string()
    }
}

fn value_items(
    workspace: &Workspace,
    resolver: &al_syntax::TypeResolver<'_>,
    position: Position,
    ty: &str,
    is_var: bool,
) -> Items {
    let expected = resolution::type_text::parse_type_expr(ty);
    typed_values(workspace, resolver, position, expected, is_var)
}

fn typed_values(
    workspace: &Workspace,
    resolver: &al_syntax::TypeResolver<'_>,
    position: Position,
    expected: ResolvedType,
    is_var: bool,
) -> Items {
    let ty = resolution::type_text::format_type_detail(
        &expected.type_name,
        expected.type_subtype.as_deref(),
    );
    let boolean = expected.type_name.eq_ignore_ascii_case("Boolean");
    let is_enum =
        expected.type_name.eq_ignore_ascii_case("Enum") && expected.type_subtype.is_some();
    let system_option = !is_enum
        && !boolean
        && workspace
            .semantic_cache
            .read()
            .map_err(|_| WorkspaceStateError::Poisoned {
                component: "semantic_cache",
            })?
            .get_type(&ty)
            .is_some_and(|t| !t.enum_values.is_empty());
    if !boolean && !is_enum && !system_option {
        return Ok(None);
    }
    let mut items = Vec::new();
    if !is_var {
        if boolean {
            items = property_completions::booleans();
        } else {
            let scope = if let Some(name) = expected.type_subtype.as_deref() {
                format!("Enum::{}", quoted_name(name))
            } else {
                ty.to_string()
            };
            for candidate in resolution::enum_completion_items(workspace, &expected)? {
                let mut item = from_lsp_completion(candidate);
                item.insert_text = Some(format!("{scope}::{}", quoted_name(&item.label)));
                items.push(item);
            }
        }
    }
    for variable in resolver.variables_at(position.into()) {
        if variable.type_name.eq_ignore_ascii_case(&expected.type_name)
            && variable
                .type_subtype
                .as_deref()
                .unwrap_or_default()
                .is_identifier(expected.type_subtype.as_deref().unwrap_or_default())
        {
            items.push(CompletionEntry {
                insert_text: needs_quoting(&variable.name).then(|| quoted_name(&variable.name)),
                label: variable.name,
                kind: CompletionKind::Variable,
                detail: Some(ty.to_owned()),
                documentation: None,
                sort_text: None,
            });
        }
    }
    Ok(Some(items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::completions::completions_native;

    fn complete(ws: &Workspace, call: &str) -> Vec<CompletionEntry> {
        let text = format!(
            r#"namespace Example.Tools;

codeunit 50100 Caller
{{
    local procedure SetFlag(Flag: Boolean) begin end;
    local procedure ReadFlag(var Flag: Boolean) begin end;
    local procedure Choose(Value: Enum "Test Status") begin end;
    local procedure Send(Value: Boolean) begin end;
    local procedure Send(Value: Integer) begin end;
    local procedure RunTest()
    var
        Cust: Record Customer;
        Enabled: Boolean;
        Amount: Integer;
        State: Enum "Test Status";
    begin
        {call};
    end;
}}"#
        );
        let (before, _) = text.split_once('|').unwrap();
        let position = Position {
            line: before.matches('\n').count() as u32,
            character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let uri = Url::parse("file:///test/calls.al").unwrap();
        ws.documents
            .replace_or_open(uri.clone(), text.replace('|', ""))
            .unwrap();
        completions_native(ws, &uri, position).unwrap()
    }

    fn labels(items: &[CompletionEntry]) -> Vec<&str> {
        let mut labels = items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        labels.sort_unstable();
        labels
    }

    #[test]
    fn boolean_parameters_offer_typed_values_and_var_requires_storage() {
        let ws = Workspace::new();
        assert_eq!(
            labels(&complete(&ws, "SetFlag(|)")),
            ["Enabled", "false", "true"]
        );
        assert_eq!(labels(&complete(&ws, "ReadFlag(|)")), ["Enabled"]);
        assert!(labels(&complete(&ws, "Send(|)")).contains(&"Amount"));
        assert!(labels(&complete(&ws, "SetFlag(Amount > |)")).contains(&"Amount"));
    }

    #[test]
    fn boolean_assignments_follow_variables_and_fields_but_not_compound_operands() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![field(1, "On Hold", "Boolean")],
        )]);
        for expr in [
            "Enabled := |",
            "Enabled := tr|",
            "Enabled :=\n          |",
            "Cust.\"On Hold\" := |",
        ] {
            assert_eq!(
                labels(&complete(&ws, expr)),
                ["Enabled", "false", "true"],
                "{expr}"
            );
        }
        for expr in ["Enabled := Amount > |", "Amount := |", "Unknown := |"] {
            assert!(labels(&complete(&ws, expr)).contains(&"Amount"), "{expr}");
        }
    }

    #[test]
    fn unqualified_system_members_are_not_hidden_by_packages_with_the_same_names() {
        use crate::resolution::test_support::{
            builtin_method, enum_entry, enum_value, field, table_entry,
        };
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(1, "Session", vec![field(1, "User ID", "Text")]),
            enum_entry(2, "Action", vec![enum_value("Post", 0)]),
        ]);
        let mut method = builtin_method("CurrentClientType", "ClientType");
        method.is_static = true;
        al_workspace::set_builtins(
            &ws,
            vec![
                al_semantic::BuiltinType {
                    name: "SessionClass".into(),
                    methods: vec![method],
                    enum_values: vec![],
                },
                al_semantic::BuiltinType {
                    name: "Action".into(),
                    methods: vec![],
                    enum_values: vec!["OK".into(), "Cancel".into()],
                },
            ],
            "test",
        );
        assert_eq!(labels(&complete(&ws, "Session.|")), ["CurrentClientType"]);
        assert_eq!(labels(&complete(&ws, "Action::|")), ["Cancel", "OK"]);
        assert_eq!(labels(&complete(&ws, "\"Action\"::|")), ["Post"]);
    }

    #[test]
    fn enum_arguments_insert_a_qualified_value_or_a_compatible_variable() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/status.al".into(),
            r#"enum 50100 "Test Status" { value(0; Ready) { } value(1; "On Hold") { } }"#.into(),
        );
        let items = complete(&ws, "Choose(|)");
        assert_eq!(labels(&items), ["On Hold", "Ready", "State"]);
        let held = items.iter().find(|item| item.label == "On Hold").unwrap();
        assert_eq!(
            held.insert_text.as_deref(),
            Some(r#"Enum::"Test Status"::"On Hold""#)
        );
    }

    #[test]
    fn record_field_arguments_use_the_target_even_for_repeated_and_value_arguments() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code[20]"), field(2, "Blocked", "Boolean")],
        )]);
        for call in [
            "Cust.SetRange(|)",
            "Cust.TestField(|)",
            "Cust.Validate(|)",
            r#"Cust.SetCurrentKey("No.", |)"#,
        ] {
            let items = complete(&ws, call);
            assert!(
                items
                    .iter()
                    .all(|entry| entry.kind == CompletionKind::Field),
                "{call}"
            );
            assert!(labels(&items).contains(&"Blocked"), "{call}");
            assert_eq!(
                items
                    .iter()
                    .find(|e| e.label == "No.")
                    .unwrap()
                    .insert_text
                    .as_deref(),
                Some("\"No.\"")
            );
        }
        for call in [
            "Cust.SetRange(Blocked, |)",
            "Cust.SetRange(Blocked, true, |)",
            "Cust.Validate(Blocked, |)",
        ] {
            assert_eq!(
                labels(&complete(&ws, call)),
                ["Enabled", "false", "true"],
                "{call}"
            );
        }
        assert!(labels(&complete(&ws, "SetFlag(Cust.|)")).contains(&"SetRange"));
    }
}
