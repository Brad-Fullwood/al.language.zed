//! Completion at an AL call argument or assignment. Field designators bind
//! against the record. Value arguments take candidates from every compatible
//! overload. An unknown expected type leaves ordinary completion available.

use al_emit::type_text::{ConversionContext, TypeShape};
use al_syntax::IdentifierText;
use al_workspace::{Workspace, WorkspaceStateError};
use url::Url;

use super::completions::{
    builtin_item, from_lsp_completion, needs_quoting, procedure_item, quoted_name, CompletionEntry,
    CompletionKind,
};
use super::{property_completions, signature, Position};
use crate::resolution::{self, ResolvedType};

type Items = Result<Option<Vec<CompletionEntry>>, WorkspaceStateError>;

struct ValueSite<'a> {
    workspace: &'a Workspace,
    uri: &'a Url,
    text: &'a str,
    tree: &'a tree_sitter::Tree,
    position: Position,
    resolver: al_syntax::TypeResolver<'a>,
}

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
    let assignment = resolution::access_path::assignment_target(prefix);
    let call = if assignment.is_none() {
        let Some(call) = al_syntax::context::call_site(prefix) else {
            return Ok(None);
        };
        // A parameter constrains the whole expression. It does not constrain
        // the next operand of a comparison or an arithmetic operation.
        let current = call.current_argument;
        let quoted = al_syntax::context::open_identifier_start(current) == Some(0);
        if !quoted && !current.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Ok(None);
        }
        Some(call)
    } else {
        None
    };
    let Some((source, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(None);
    };
    let site = ValueSite {
        workspace,
        uri,
        text: &source,
        tree: &tree,
        position,
        resolver: al_syntax::TypeResolver::new(&tree, &source),
    };
    if let Some(target) = assignment {
        let Some(expected) =
            resolution::resolve_expression_type(workspace, uri, &source, &tree, target, position)?
        else {
            return Ok(None);
        };
        let ty = resolution::type_text::format_type_detail(
            &expected.type_name,
            expected.type_subtype.as_deref(),
        );
        return site.values(&ty, ConversionContext::Assignment);
    }
    let Some(call) = call else { return Ok(None) };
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
            site.resolver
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
            let first = call.first_argument.unquote_identifier();
            if let Some(ty) = fields
                .iter()
                .find(|field| field.label.is_identifier(&first))
                .and_then(|field| field.detail.as_deref())
            {
                return site.values(ty, ConversionContext::Argument);
            }
        }
    }
    let Some(help) = signature::signature_help(workspace, uri, position)? else {
        return Ok(None);
    };
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for arg in help
        .signatures
        .iter()
        .filter_map(|sig| sig.parameters.get(index as usize))
    {
        if !seen.insert((arg.type_name.identifier_key(), arg.is_var)) {
            continue;
        }
        let context = if arg.is_var {
            ConversionContext::VarArgument
        } else {
            ConversionContext::Argument
        };
        let Some(values) = site.values(&arg.type_name, context)? else {
            return Ok(None);
        };
        items.extend(values);
    }
    Ok((!seen.is_empty()).then_some(items))
}

impl ValueSite<'_> {
    fn values(&self, ty: &str, context: ConversionContext) -> Items {
        let expected = TypeShape::parse(ty);
        if !expected.dimensions.is_empty() {
            return Ok(None);
        }
        let boolean = expected.keyword().eq_ignore_ascii_case("Boolean");
        let is_enum = expected.keyword().eq_ignore_ascii_case("Enum") && expected.subject.is_some();
        let system_option = !boolean
            && !is_enum
            && self
                .workspace
                .semantic_cache
                .read()
                .map_err(|_| WorkspaceStateError::Poisoned {
                    component: "semantic_cache",
                })?
                .get_type(ty)
                .is_some_and(|t| !t.enum_values.is_empty());
        let finite = boolean || is_enum || system_option;
        if !finite && expected.accepts_value(&expected, context) != Some(true) {
            // Variant, Joker and incomplete declarations have no closed set.
            return Ok(None);
        }
        let compatible = |value: &str| {
            let candidate = TypeShape::parse(value);
            if finite {
                // Only the named enum's own members are useful suggestions,
                // even when the compiler can convert arbitrary integers.
                return candidate.dimensions.is_empty()
                    && expected.overload_key() == candidate.overload_key();
            }
            expected.accepts_value(&candidate, context) == Some(true)
        };
        let by_ref = context == ConversionContext::VarArgument;
        let mut items = Vec::new();
        if !by_ref && boolean {
            items = property_completions::booleans();
        } else if !by_ref && (is_enum || system_option) {
            let resolved = resolution::type_text::parse_type_expr(ty);
            let scope = if let Some(name) = resolved.type_subtype.as_deref() {
                format!("Enum::{}", quoted_name(name))
            } else {
                ty.to_owned()
            };
            for candidate in resolution::enum_completion_items(self.workspace, &resolved)? {
                let mut item = from_lsp_completion(candidate);
                item.insert_text = Some(format!("{scope}::{}", quoted_name(&item.label)));
                items.push(item);
            }
        }
        for variable in self.resolver.variables_at(self.position.into()) {
            if by_ref && variable.scope == al_syntax::type_resolver::VariableScope::SelfImplicit {
                continue;
            }
            let candidate = resolution::type_text::format_type_detail(
                &variable.type_name,
                variable.type_subtype.as_deref(),
            );
            if compatible(&candidate) {
                items.push(CompletionEntry {
                    insert_text: needs_quoting(&variable.name).then(|| quoted_name(&variable.name)),
                    sort_text: Some(format!("0_{}", variable.name)),
                    label: variable.name,
                    kind: CompletionKind::Variable,
                    detail: Some(candidate),
                    documentation: None,
                });
            }
        }
        if !by_ref {
            let symbols = super::source_symbols(self.workspace, self.uri, self.tree, self.text);
            for procedure in super::local_procedures(&symbols, self.position) {
                if procedure
                    .detail
                    .as_deref()
                    .and_then(resolution::type_text::extract_return_type)
                    .is_some_and(compatible)
                {
                    items.push(procedure_item(procedure));
                }
            }
            // Finite domains have their own literal choices. Keep those short
            // lists free of general-purpose functions like Confirm.
            if !finite {
                items.extend(
                    al_syntax::language_data::builtin_functions()
                        .iter()
                        .filter(|f| f.return_type.as_deref().is_some_and(compatible))
                        .map(builtin_item),
                );
            }
        }
        Ok(Some(items))
    }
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
    local procedure PickDate(Value: Date) begin end;
    local procedure WriteDate(var Value: Date) begin end;
    local procedure PickText(Value: Text) begin end;
    local procedure WriteCode(var Value: Code[20]) begin end;
    local procedure PickNumber(Value: Decimal) begin end;
    local procedure ChangeNumber(var Value: Integer) begin end;
    local procedure PickCustomer(Value: Record Customer) begin end;
    local procedure NextDue(): Date begin exit(Today()); end;
    local procedure RunTest()
    var
        Cust: Record Customer;
        Enabled: Boolean;
        Amount: Integer;
        Price: Decimal;
        Due: Date;
        BigQty: BigInteger;
        ShipCode: Code[20];
        CaptionText: Text;
        DescriptionLabel: Label 'Ship';
        TempCust: Record Customer temporary;
        Inventory: Record Item;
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
    fn typed_calls_use_the_native_conversion_rules_and_limit_var_to_storage() {
        let ws = Workspace::new();
        let dates = complete(&ws, "PickDate(|)");
        let dates = labels(&dates);
        for date in ["Today", "Due", "WorkDate", "NextDue"] {
            assert!(dates.contains(&date), "{date} in {dates:?}");
        }
        for other in [
            "Message", "Amount", "ClearAll", "Enabled", "true", "PickDate",
        ] {
            assert!(!dates.contains(&other), "{other} in {dates:?}");
        }
        assert_eq!(labels(&complete(&ws, "WriteDate(|)")), ["Due"]);
        assert_eq!(labels(&complete(&ws, "WriteCode(|)")), ["ShipCode"]);
        assert_eq!(
            labels(&complete(&ws, "ChangeNumber(|)")),
            ["Amount", "BigQty"]
        );
        assert_eq!(
            labels(&complete(&ws, "PickCustomer(|)")),
            ["Cust", "TempCust"]
        );
        for expr in ["PickText(|)", "CaptionText := |"] {
            let values = complete(&ws, expr);
            let names = labels(&values);
            for text in ["CaptionText", "DescriptionLabel", "ShipCode", "Format"] {
                assert!(names.contains(&text), "{expr}: {text} in {names:?}");
            }
            assert!(
                !names.contains(&"Message") && !names.contains(&"Amount"),
                "{expr}"
            );
        }
        for expr in ["PickNumber(|)", "Amount := |"] {
            let values = complete(&ws, expr);
            let names = labels(&values);
            for number in ["Amount", "Price", "BigQty"] {
                assert!(names.contains(&number), "{expr}: {number} in {names:?}");
            }
            assert!(
                !names.contains(&"Enabled") && !names.contains(&"true"),
                "{expr}"
            );
        }
    }

    #[test]
    fn overloads_keep_the_union_of_applicable_value_types() {
        let ws = Workspace::new();
        let values = complete(&ws, "Send(|)");
        let names = labels(&values);
        for name in ["true", "false", "Enabled", "Amount"] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        for name in ["ClearAll", "Due", "Message", "ShipCode"] {
            assert!(!names.contains(&name), "{name} in {names:?}");
        }
    }

    #[test]
    fn record_value_parameters_follow_quoted_field_names() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![
                field(1, "No.", "Code[20]"),
                field(2, "Prices Including VAT", "Boolean"),
                field(3, "Ship \"Today\"", "Boolean"),
            ],
        )]);
        for call in [
            r#"Cust.Validate("Prices Including VAT", |)"#,
            r#"Cust.TestField("Prices Including VAT", |)"#,
            r#"Cust.SetRange("Ship ""Today""", false, |)"#,
            r#"Cust.ModifyAll("Prices Including VAT", |)"#,
        ] {
            assert_eq!(
                labels(&complete(&ws, call)),
                ["Enabled", "false", "true"],
                "{call}"
            );
        }
        let values = complete(&ws, r#"Cust.SetRange("No.", ShipCode, |)"#);
        let names = labels(&values);
        assert!(names.contains(&"ShipCode") && names.contains(&"CaptionText"));
        assert!(!names.contains(&"Amount") && !names.contains(&"true"));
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
