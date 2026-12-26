//! Signature help query.

use al_syntax::IdentifierText;
use std::sync::Arc;

use url::Url;

use super::Position;
use crate::resolution;
use al_workspace::{Workspace, WorkspaceStateError};

/// A parameter in a signature help display (label + optional docs).
/// Distinct from al_syntax::ParameterInfo which holds parsed name/type/is_var.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureParameterInfo {
    #[serde(skip)]
    pub(crate) type_name: String,
    #[serde(skip)]
    pub(crate) is_var: bool,
    pub label: String,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureInfo {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<SignatureParameterInfo>,
    #[serde(rename = "activeParameter")]
    pub active_parameter: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureHelpResult {
    pub signatures: Vec<SignatureInfo>,
    #[serde(rename = "activeSignature")]
    pub active_signature: Option<u32>,
    #[serde(rename = "activeParameter")]
    pub active_parameter: Option<u32>,
}

/// per-overload primitive; callers collect a `Vec<SignatureInfo>` across all overloads
/// matching a name, then assemble the SignatureHelpResult themselves.
fn build_signature_info_from_method(
    method: &al_symbols::MethodSymbol,
    active_param: u32,
) -> SignatureInfo {
    let params: Vec<SignatureParameterInfo> = method
        .parameters
        .iter()
        .map(|p| SignatureParameterInfo {
            type_name: p.type_name.clone(),
            is_var: p.is_var,
            label: p.to_string(),
            documentation: None,
        })
        .collect();
    let params_str: Vec<String> = method.parameters.iter().map(|p| p.to_string()).collect();
    let return_str = method
        .return_type
        .as_ref()
        .map(|r| format!(": {}", r))
        .unwrap_or_default();
    SignatureInfo {
        label: format!("{}({}){}", method.name, params_str.join("; "), return_str),
        documentation: None,
        parameters: params,
        active_parameter: Some(active_param),
    }
}

/// Pick the index of the signature whose parameter count first exceeds
/// `active_param` — the one most likely to match the partially-typed call.
///
/// If no signature has enough parameters (the user has typed past every
/// overload's max arg count — e.g. `Foo(a, b, c, d, e,` where the longest
/// overload only has 3 params), fall back to the **widest** signature so
/// the editor at least highlights the last valid slot rather than slot 0
/// of the first overload, which usually doesn't even exist in the
/// trailing-arg position.
fn pick_active_signature(signatures: &[SignatureInfo], active_param: u32) -> u32 {
    if let Some(idx) = signatures
        .iter()
        .position(|s| s.parameters.len() as u32 > active_param)
    {
        return idx as u32;
    }
    signatures
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.parameters.len())
        .map_or(0, |(idx, _)| idx as u32)
}

/// Convert a detail string into `ParameterInfo` entries.
///
/// Uses `parse_detail_params` for paren-depth-aware splitting; `raw_label` from the triple
/// is used as the LSP label so that the `var` modifier is preserved for clients.
fn parse_parameters_from_detail(detail: &str) -> Vec<SignatureParameterInfo> {
    super::parse_detail_params(detail)
        .into_iter()
        .map(|(raw_label, _, type_name)| SignatureParameterInfo {
            type_name,
            is_var: raw_label
                .split_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("var")),
            label: raw_label,
            documentation: None,
        })
        .collect()
}

pub fn signature_help(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<SignatureHelpResult>, WorkspaceStateError> {
    let builtins = {
        let guard = workspace
            .builtins
            .read()
            .map_err(|_| WorkspaceStateError::Poisoned {
                component: "builtins",
            })?;
        Arc::clone(&guard)
    };
    Ok(signature_help_inner(workspace, uri, position, &builtins))
}

fn signature_help_inner(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    builtins: &[al_semantic::BuiltinType],
) -> Option<SignatureHelpResult> {
    let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let prefix = al_syntax::context::prefix_at(&text, position.line, position.character)?;
    let call = al_syntax::context::call_site(prefix)?;
    let name = call.name.unquote_identifier();
    let active = call.active_parameter;
    let mut receiver = None;
    if call.before_name.ends_with('.') {
        // A member call never falls back to a local or global of the same
        // name. This is particularly important for Get, Modify and Run.
        let expression = receiver_expression(&call)?;
        if !expression.eq_ignore_ascii_case("this") {
            receiver = Some(
                resolution::resolve_expression_type(
                    workspace,
                    uri,
                    &text,
                    &tree,
                    &expression,
                    position,
                )
                .ok()??,
            );
        }
    }

    if let Some(receiver) = receiver {
        return receiver_signatures(workspace, uri, position, &receiver, &name, active);
    }

    let cached = uri.to_file_path().ok().and_then(|path| {
        let source = workspace.file_index.cached_parse_entry(&path)?;
        if source.0.as_str() != text.as_str() {
            return None;
        }
        workspace.file_index.cached_symbol_entry(&path)
    });
    let symbols =
        cached.unwrap_or_else(|| Arc::new(al_syntax::extract_document_symbols(&tree, &text)));
    let signatures = symbols
        .iter()
        .filter(|object| {
            object.range.start.line <= position.line && position.line <= object.range.end.line
        })
        .flat_map(|object| object.children.iter().flatten())
        .filter(|child| {
            child.name.is_identifier(&name) && super::is_procedure_symbol(child.kind.into())
        })
        .map(|child| source_signature(child, active))
        .collect();
    if let Some(result) = help_for(signatures, active) {
        return Some(result);
    }
    if call.before_name.ends_with('.') {
        return None;
    }
    if let Some(result) = implicit_rec_signature(&tree, &text, position, builtins, &name, active) {
        return Some(result);
    }
    // Only compiler static functions that AL permits without a receiver are
    // candidates. Never use an arbitrary instance method as a global.
    let global = al_syntax::language_data::builtin_function_by_name(&name);
    let signatures = builtins
        .iter()
        .filter(|owner| {
            matches!(owner.name.as_str(), "SystemClass" | "DialogClass") || global.is_some()
        })
        .flat_map(|owner| &owner.methods)
        .filter(|method| method.is_static && method.name.is_identifier(&name))
        .map(|method| builtin_signature_info("", method, active))
        .collect();
    help_for(signatures, active).or_else(|| {
        let function = global?;
        let parameters = function
            .parameters
            .iter()
            .map(|parameter| SignatureParameterInfo {
                type_name: parameter.r#type.clone(),
                is_var: false,
                label: format!("{}: {}", parameter.name, parameter.r#type),
                documentation: (!parameter.description.is_empty())
                    .then(|| parameter.description.clone()),
            })
            .collect();
        help_for(
            vec![SignatureInfo {
                label: function.signature.clone(),
                documentation: Some(function.description.clone()),
                parameters,
                active_parameter: Some(active),
            }],
            active,
        )
    })
}

pub(super) fn receiver_expression(call: &al_syntax::context::CallSite<'_>) -> Option<String> {
    let before = call.before_name.rsplit('\n').next()?;
    let (receiver, kind) = resolution::access_path::receiver_before_operator(before)?;
    (kind == resolution::AccessKind::Member).then_some(receiver)
}

fn help_for(signatures: Vec<SignatureInfo>, active: u32) -> Option<SignatureHelpResult> {
    (!signatures.is_empty()).then(|| SignatureHelpResult {
        active_signature: Some(pick_active_signature(&signatures, active)),
        active_parameter: Some(active),
        signatures,
    })
}

fn source_signature(child: &al_syntax::SyntaxDocumentSymbol, active: u32) -> SignatureInfo {
    let detail = child.detail.as_deref().unwrap_or("()");
    SignatureInfo {
        label: format!("{}{}", child.name, detail),
        documentation: None,
        parameters: parse_parameters_from_detail(detail),
        active_parameter: Some(active),
    }
}

fn receiver_signatures(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    receiver: &resolution::ResolvedType,
    name: &str,
    active: u32,
) -> Option<SignatureHelpResult> {
    let mut signatures = Vec::new();
    if let Some(subtype) = receiver.type_subtype.as_deref() {
        resolution::workspace_objects::visit_receiver_sources(
            workspace,
            receiver,
            Some((uri, position)),
            |source| {
                signatures.extend(
                    source
                        .procedures(Some(name))
                        .map(|child| source_signature(child, active)),
                );
            },
        );
        for object in
            resolution::members::composed_members_for(workspace, subtype, &receiver.type_name)
        {
            signatures.extend(
                object
                    .methods
                    .iter()
                    .filter(|method| !method.is_local && method.name.is_identifier(name))
                    .map(|method| build_signature_info_from_method(method, active)),
            );
        }
    }
    if let Some(result) = help_for(signatures, active) {
        return Some(result);
    }
    let cache = workspace.semantic_cache.read().ok()?;
    let builtin = resolution::members::builtin_for(&cache, receiver)?;
    let owner = receiver
        .type_name
        .strip_suffix("Class")
        .unwrap_or(&receiver.type_name);
    let signatures = resolution::members::builtin_methods(builtin, receiver)
        .filter(|method| method.name.is_identifier(name))
        .map(|method| builtin_signature_info(owner, &method, active))
        .collect();
    help_for(signatures, active)
}

/// The `Record` method an unqualified call inside a table object resolves to.
///
/// AL gives a table's own code an implicit `Rec`, so `Modify(` in a table
/// trigger is `Rec.Modify(`.
fn implicit_rec_signature(
    tree: &tree_sitter::Tree,
    text: &str,
    position: Position,
    builtins: &[al_semantic::BuiltinType],
    func_name: &str,
    active_param: u32,
) -> Option<SignatureHelpResult> {
    if !enclosing_object_has_implicit_rec(tree, text, position) {
        return None;
    }
    let record = builtins
        .iter()
        .find(|builtin| builtin.name.eq_ignore_ascii_case("TableClass"))
        .or_else(|| {
            builtins
                .iter()
                .find(|builtin| builtin.name.eq_ignore_ascii_case("Record"))
        })?;
    let signatures: Vec<SignatureInfo> = record
        .methods
        .iter()
        .filter(|method| method.name.is_identifier(func_name))
        .map(|method| builtin_signature_info("Record", method, active_param))
        .collect();
    help_for(signatures, active_param)
}

/// True when the object declaration containing `position` is a table or table
/// extension, the two kinds whose code carries an implicit `Rec`.
fn enclosing_object_has_implicit_rec(
    tree: &tree_sitter::Tree,
    text: &str,
    position: Position,
) -> bool {
    let point = tree_sitter::Point {
        row: position.line as usize,
        column: position.character as usize,
    };
    al_syntax::find_object_declarations(tree, text)
        .into_iter()
        .filter(|info| {
            point.row >= info.range.start_point.row && point.row <= info.range.end_point.row
        })
        .any(|info| matches!(info.kind.as_str(), "table" | "tableextension"))
}

fn builtin_signature_info(
    type_name: &str,
    method: &al_semantic::BuiltinMethod,
    active_param: u32,
) -> SignatureInfo {
    let parameters: Vec<SignatureParameterInfo> = method
        .parameters
        .iter()
        .map(|parameter| SignatureParameterInfo {
            type_name: parameter.type_name.clone(),
            is_var: parameter.is_var,
            label: parameter.to_string(),
            documentation: None,
        })
        .collect();
    let mut label = resolution::format_builtin_signature(method);
    if !type_name.is_empty() {
        label = format!("{type_name}.{label}");
    }
    let documentation = if method.documentation.is_empty() {
        None
    } else {
        Some(resolution::format_xml_doc(&method.documentation))
    };
    SignatureInfo {
        label,
        documentation,
        parameters,
        active_parameter: Some(active_param),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature_help(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
    ) -> Option<SignatureHelpResult> {
        super::signature_help(workspace, uri, position).unwrap()
    }

    #[test]
    fn signature_help_reports_poisoned_builtins() {
        let ws = Workspace::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ws.builtins.write().expect("builtins write lock");
            panic!("poison builtins for test");
        }));

        let error = super::signature_help(
            &ws,
            &Url::parse("file:///test/poisoned-signature.al").expect("uri"),
            Position {
                line: 0,
                character: 0,
            },
        )
        .expect_err("poisoned builtins must fail signature help");
        assert_eq!(
            error.to_string(),
            "workspace state lock 'builtins' is poisoned"
        );
    }

    /// Verify that `parse_parameters_from_detail` correctly turns the detail string produced
    /// by `extract_document_symbols` into individual `ParameterInfo` entries.  This is the
    /// exact shape a workspace procedure has: the label comes back as the trimmed parameter
    /// text (including any `var` prefix) so that LSP clients can highlight the active param.
    #[test]
    fn test_parse_parameters_from_detail_workspace_proc() {
        // Typical workspace procedure detail string: "(var SalesHeader: Record; Preview: Boolean): Boolean"
        let detail = "(var SalesHeader: Record; Preview: Boolean): Boolean";
        let params = parse_parameters_from_detail(detail);

        assert_eq!(
            params.len(),
            2,
            "expected 2 parameters, got {}",
            params.len()
        );
        assert_eq!(params[0].label, "var SalesHeader: Record");
        assert_eq!(params[1].label, "Preview: Boolean");
    }

    #[test]
    fn test_parse_parameters_from_detail_no_params() {
        let params = parse_parameters_from_detail("(): Boolean");
        assert!(
            params.is_empty(),
            "expected empty params for no-arg proc, got {:?}",
            params.iter().map(|p| &p.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_parse_parameters_from_detail_single_param() {
        let params = parse_parameters_from_detail("(Value: Text[50])");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].label, "Value: Text[50]");
    }

    #[test]
    fn test_parse_parameters_from_detail_quoted_name() {
        // AL allows quoted identifiers in parameters
        let params = parse_parameters_from_detail("(\"Sales Line\": Record; Qty: Decimal)");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].label, "\"Sales Line\": Record");
        assert_eq!(params[1].label, "Qty: Decimal");
    }

    use al_symbols::{MethodSymbol, ParameterSymbol};

    fn make_method(name: &str, params: Vec<&str>, return_type: Option<&str>) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: params
                .into_iter()
                .map(|p| ParameterSymbol {
                    name: p.to_string(),
                    type_name: "Text".to_string(),
                    is_var: false,
                })
                .collect(),
            return_type: return_type.map(|s| s.to_string()),
            attributes: vec![],
            is_local: false,
        }
    }

    fn at_marker(workspace: &Workspace, code: &str) -> Option<SignatureHelpResult> {
        let (before, _) = code.split_once('|').unwrap();
        let position = Position {
            line: before.matches('\n').count() as u32,
            character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let uri = Url::parse("file:///test/calls.al").unwrap();
        workspace
            .documents
            .replace_or_open(uri.clone(), code.replace('|', ""))
            .unwrap();
        signature_help(workspace, &uri, position)
    }

    #[test]
    fn namespace_and_using_do_not_hide_local_overloads_or_mix_sibling_objects() {
        let src = r#"namespace Acme.Tools;
using System.IO;

codeunit 50110 Other
{
    local procedure Post(Leak: Date) begin end;
}

codeunit 50111 Caller
{
    local procedure Post(Amount: Decimal) begin end;
    local procedure Post(Amount: Decimal; Preview: Boolean) begin end;

    procedure RunTest()
    begin
        Post(
            Round(1, 2), // ,)
            |true);
    end;
}"#;
        let result = at_marker(&Workspace::new(), src).unwrap();
        assert_eq!(result.signatures.len(), 2, "{result:?}");
        assert_eq!(result.active_parameter, Some(1));
        assert_eq!(result.active_signature, Some(1));
        assert!(result.signatures[1].label.contains("Preview: Boolean"));
        assert!(!result.signatures.iter().any(|s| s.label.contains("Leak")));
    }

    #[test]
    fn packaged_receivers_need_no_workspace_source_and_respect_kind_and_visibility() {
        let ws = Workspace::new();
        let mut local = make_method("Lookup", vec!["Hidden"], None);
        local.is_local = true;
        let entry = |kind, method| al_symbols::SymbolEntry {
            kind,
            id: 50122,
            name: "Buffer".into(),
            package: "Example".into(),
            methods: vec![method, local.clone()],
            ..Default::default()
        };
        ws.symbols.add_entries(&[
            entry(
                al_symbols::ObjectKind::Page,
                make_method("Lookup", vec!["WrongPage"], None),
            ),
            entry(
                al_symbols::ObjectKind::Table,
                make_method("Lookup", vec!["CorrectTable"], None),
            ),
        ]);
        let result = at_marker(&ws, "codeunit 50110 C\n{\n    procedure P(Buf: Record Buffer)\n    begin\n        Buf.Lookup(|);\n    end;\n}").unwrap();
        assert_eq!(result.signatures.len(), 1, "{result:?}");
        assert_eq!(result.signatures[0].label, "Lookup(CorrectTable: Text)");
    }

    #[test]
    fn only_accessible_workspace_overloads_are_shown() {
        let ws = Workspace::new();
        ws.file_index.add_file("/test/worker.al".into(),
            "codeunit 50101 Worker\n{\n    local procedure Act(Secret: Text) begin end;\n    procedure Act(Preview: Boolean) begin end;\n    procedure Act(Amount: Decimal) begin end;\n}".into());
        let result = at_marker(&ws, "codeunit 50102 C\n{\n    procedure P(W: Codeunit Worker)\n    begin\n        W.Act(|);\n    end;\n}").unwrap();
        assert_eq!(result.signatures.len(), 2, "{result:?}");
        assert!(!result.signatures.iter().any(|s| s.label.contains("Secret")));
    }

    #[test]
    fn builtin_methods_are_bound_to_the_receiver_and_its_generic_parameters() {
        let ws = Workspace::new();
        let types = serde_json::from_str(r#"[
            {"name":"FieldRefClass","methods":[{"name":"TestField","returnType":"None"}]},
            {"name":"TableClass","methods":[{"name":"TestField","parameters":[{"name":"Field","typeName":"Joker"}]}]},
            {"name":"ListClass","methods":[{"name":"Add","parameters":[{"name":"Value","typeName":"T"}]}]},
            {"name":"DictionaryClass","methods":[{"name":"Get","parameters":[{"name":"Key","typeName":"TKey"}],"returnType":"TValue"}]},
            {"name":"TextClass","methods":[{"name":"Contains","returnType":"Boolean"},{"name":"CopyStr","isStatic":true,"returnType":"Text"}]}
        ]"#).unwrap();
        al_workspace::set_builtins(&ws, types, "fixture");
        let check = |call: &str| {
            at_marker(&ws, &format!("codeunit 50100 C\n{{\n    procedure P(Rec2: Record Customer; Txt: Text)\n    var\n        L: List of [Integer];\n        D: Dictionary of [Code[20], List of [Text]];\n    begin\n        {call}(|);\n    end;\n}}"))
        };
        for (call, expected) in [
            ("Rec2.TestField", "Record.TestField(Field: Joker)"),
            ("L.Add", "List of [Integer].Add(Value: Integer)"),
            (
                "D.Get",
                "Dictionary of [Code[20], List of [Text]].Get(Key: Code[20]): List of [Text]",
            ),
            ("Txt.Contains", "Text.Contains(): Boolean"),
            ("Text.CopyStr", "Text.CopyStr(): Text"),
        ] {
            let help = check(call).unwrap_or_else(|| panic!("no help for {call}"));
            assert_eq!(help.signatures.len(), 1);
            assert_eq!(help.signatures[0].label, expected);
        }
        for call in [
            "Unknown.TestField",
            "Txt.CopyStr",
            "Txt.TestField",
            "Text.Contains",
            "TestField",
        ] {
            assert!(check(call).is_none(), "unexpected help for {call}");
        }
    }

    /// collecting per-overload SignatureInfo from MethodSymbol must
    /// produce one entry per overload — the building block for the
    /// overload-collection upgrade applied to the package-symbol path.
    #[test]
    fn build_signature_info_emits_one_per_overload() {
        let m_zero = make_method("Send", vec![], Some("Boolean"));
        let m_one = make_method("Send", vec!["Address"], Some("Boolean"));
        let m_two = make_method("Send", vec!["Address", "Subject"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m_zero, 0);
        let s1 = build_signature_info_from_method(&m_one, 0);
        let s2 = build_signature_info_from_method(&m_two, 0);

        assert_eq!(s0.label, "Send(): Boolean");
        assert_eq!(s1.label, "Send(Address: Text): Boolean");
        assert_eq!(s2.label, "Send(Address: Text; Subject: Text): Boolean");

        // Active parameter mirrors the request — clients use this to
        // highlight which slot the cursor is in.
        assert_eq!(s0.active_parameter, Some(0));
        assert_eq!(s1.active_parameter, Some(0));
        assert_eq!(s2.active_parameter, Some(0));
    }

    /// pick_active_signature returns the index of the first signature
    /// whose parameter count exceeds active_param — the most-likely-overload
    /// rule used by both signature_help and resolve_receiver_signature.
    #[test]
    fn pick_active_signature_picks_first_compatible_overload() {
        let m0 = make_method("Send", vec![], Some("Boolean"));
        let m1 = make_method("Send", vec!["A"], Some("Boolean"));
        let m2 = make_method("Send", vec!["A", "B"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 1);
        let s1 = build_signature_info_from_method(&m1, 1);
        let s2 = build_signature_info_from_method(&m2, 1);

        let sigs = vec![s0, s1, s2];

        // active_param = 1 — the cursor is at the second slot. The
        // 2-arg overload is the first whose parameter count > 1.
        assert_eq!(pick_active_signature(&sigs, 1), 2);
        // active_param = 0 — even the no-arg overload satisfies > 0
        // for the 1-arg one (params.len() == 1 > 0). Index 1 is first match.
        assert_eq!(pick_active_signature(&sigs, 0), 1);
    }

    /// when no signature has enough parameters for the
    /// requested `active_param`, fall back to the **widest** overload
    /// rather than the first (index 0). This way the editor's
    /// parameter-highlight at least lands inside a real argument list
    /// instead of the first overload's nonexistent slot 0.
    #[test]
    fn pick_active_signature_falls_back_to_widest_when_no_match() {
        let m0 = make_method("Send", vec![], Some("Boolean"));
        let m1 = make_method("Send", vec!["A"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 5);
        let s1 = build_signature_info_from_method(&m1, 5);

        let sigs = vec![s0, s1];

        // active_param = 5 — neither overload has 6 parameters. m1 has
        // the widest (1 param), so its index (1) should be picked. The
        // previous behaviour returned 0 which is the no-arg overload —
        // a worse UI choice because slot 5 doesn't exist there either.
        assert_eq!(pick_active_signature(&sigs, 5), 1);
    }

    #[test]
    fn pick_active_signature_widest_with_ties_picks_last() {
        // when two overloads tie on parameter count and
        // neither accommodates `active_param`, the fallback picks one
        // of them — the exact one isn't load-bearing for the user. The
        // implementation uses `Iterator::max_by_key`, which by Rust's
        // documented behaviour returns the LAST maximum, so the second
        // tied overload wins. This test pins that behaviour so a future
        // refactor that switches to e.g. a fold-based first-wins
        // doesn't silently flip the choice.
        let m0 = make_method("Send", vec!["A", "B"], Some("Boolean"));
        let m1 = make_method("Send", vec!["C", "D"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 7);
        let s1 = build_signature_info_from_method(&m1, 7);

        assert_eq!(pick_active_signature(&[s0, s1], 7), 1);
    }

    #[test]
    fn build_signature_info_no_return_type_omits_colon() {
        let m = make_method("DoWork", vec!["A", "B"], None);
        let s = build_signature_info_from_method(&m, 1);

        assert_eq!(s.label, "DoWork(A: Text; B: Text)");
        assert!(
            !s.label.contains(':') || s.label.contains(": Text"),
            "no return-type colon should be appended, label = {}",
            s.label
        );
        assert_eq!(s.parameters.len(), 2);
        assert_eq!(s.parameters[0].label, "A: Text");
        assert!(s.documentation.is_none());
        assert!(s.parameters.iter().all(|p| p.documentation.is_none()));
    }

    #[test]
    fn build_signature_info_preserves_var_modifier() {
        let m = MethodSymbol {
            name: "Modify".to_string(),
            parameters: vec![ParameterSymbol {
                name: "Rec".to_string(),
                type_name: "Record".to_string(),
                is_var: true,
            }],
            return_type: Some("Boolean".to_string()),
            attributes: vec![],
            is_local: false,
        };
        let s = build_signature_info_from_method(&m, 0);

        assert_eq!(s.label, "Modify(var Rec: Record): Boolean");
        assert_eq!(s.parameters.len(), 1);
        assert_eq!(s.parameters[0].label, "var Rec: Record");
    }

    #[test]
    fn build_signature_info_forwards_out_of_range_active_param() {
        let m = make_method("Tiny", vec!["A"], Some("Integer"));
        let s = build_signature_info_from_method(&m, 99);
        assert_eq!(s.active_parameter, Some(99));
    }

    #[test]
    fn pick_active_signature_empty_slice_returns_zero() {
        assert_eq!(pick_active_signature(&[], 0), 0);
        assert_eq!(pick_active_signature(&[], 42), 0);
    }

    #[test]
    fn pick_active_signature_single_matching_overload() {
        let m = make_method("Solo", vec!["A", "B", "C"], Some("Boolean"));
        let s = build_signature_info_from_method(&m, 1);
        assert_eq!(pick_active_signature(&[s], 1), 0);
    }

    #[test]
    fn parse_parameters_from_detail_no_parens() {
        assert!(parse_parameters_from_detail("DoWork").is_empty());
        assert!(parse_parameters_from_detail("").is_empty());
    }

    #[test]
    fn parse_parameters_from_detail_nested_parens_in_type() {
        let detail = "(Items: List of [Integer]; Opt: Option(A,B,C)): Boolean";
        let params = parse_parameters_from_detail(detail);
        assert_eq!(params.len(), 2, "got {:?}", params);
        assert_eq!(params[0].label, "Items: List of [Integer]");
        assert_eq!(params[1].label, "Opt: Option(A,B,C)");
    }

    use al_workspace::Workspace;

    const SRC: &str = "codeunit 50100 \"Sig CU\"\n{\n    procedure Compute(Amount: Decimal; Factor: Integer): Decimal\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Compute(\n    end;\n}\n";

    /// `Cust.Modify(` names the record method, not the same-named procedure
    /// next to it in the file. `Get`, `Run`, `Init`, `Insert`, `Delete`,
    /// `Validate` and `Find` collide the same way.
    #[test]
    fn a_receiver_qualified_call_does_not_answer_with_a_same_named_local_procedure() {
        const SHADOWED: &str = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Modify(Reason: Text; Silent: Boolean)\n    begin\n    end;\n\n    procedure Post(var Cust: Record Customer)\n    begin\n        Cust.Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/shadowed.al").expect("uri");
        ws.documents
            .open(uri.clone(), SHADOWED.to_string())
            .unwrap();
        let lines: Vec<&str> = SHADOWED.lines().collect();
        let call_line = lines
            .iter()
            .position(|line| line.trim_start().starts_with("Cust.Modify("))
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        );

        if let Some(result) = result {
            for signature in &result.signatures {
                assert!(
                    !signature.label.starts_with("Modify(Reason"),
                    "Cust.Modify( must not resolve to the local procedure: {}",
                    signature.label
                );
            }
        }
    }

    /// The same file, the same name, called bare: now the local procedure is
    /// the right answer.
    #[test]
    fn an_unqualified_call_still_answers_with_the_local_procedure() {
        const SHADOWED: &str = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Modify(Reason: Text; Silent: Boolean)\n    begin\n    end;\n\n    procedure Post()\n    begin\n        Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/bare.al").expect("uri");
        ws.documents
            .open(uri.clone(), SHADOWED.to_string())
            .unwrap();
        let lines: Vec<&str> = SHADOWED.lines().collect();
        let call_line = lines
            .iter()
            .position(|line| line.trim_start() == "Modify(")
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("the unqualified form resolves in the current file");
        assert!(
            result.signatures[0].label.starts_with("Modify(Reason"),
            "label = {}",
            result.signatures[0].label
        );
    }

    #[test]
    fn has_receiver_reads_the_qualified_form() {
        let has_receiver = |prefix| {
            al_syntax::context::call_site(prefix)
                .and_then(|call| receiver_expression(&call))
                .is_some()
        };
        assert!(has_receiver("        Cust.Modify("));
        assert!(has_receiver("        SalesHeader.Insert("));
        assert!(!has_receiver("        Modify("));
        assert!(!has_receiver("        Modify(100, "));
        assert!(!has_receiver("        "));
    }

    fn record_builtin() -> Vec<al_semantic::BuiltinType> {
        vec![
            al_semantic::BuiltinType {
                name: "Record".to_string(),
                methods: vec![al_semantic::BuiltinMethod {
                    is_static: false,
                    name: "Modify".to_string(),
                    parameters: vec![],
                    return_type: Some("Boolean".to_string()),
                    documentation: String::new(),
                }],
                enum_values: Vec::new(),
            },
            al_semantic::BuiltinType {
                name: "Codeunit".to_string(),
                methods: vec![al_semantic::BuiltinMethod {
                    is_static: false,
                    name: "Modify".to_string(),
                    parameters: vec![],
                    return_type: None,
                    documentation: String::new(),
                }],
                enum_values: Vec::new(),
            },
        ]
    }

    /// A bare `Modify(` inside a table is `Rec.Modify(`.
    #[test]
    fn a_bare_call_in_a_table_resolves_to_the_implicit_rec_method() {
        let src = "table 50100 \"Ship Log\"\n{\n    fields { field(1; \"No.\"; Code[20]) { } }\n\n    procedure Touch()\n    begin\n        Modify(\n    end;\n}\n";
        let parsed = al_syntax::AlParser::parse_quick(src);
        let line = src
            .lines()
            .position(|line| line.trim_start() == "Modify(")
            .expect("call line") as u32;

        let result = implicit_rec_signature(
            &parsed.tree,
            src,
            Position {
                line,
                character: 15,
            },
            &record_builtin(),
            "Modify",
            0,
        )
        .expect("a table's own code carries an implicit Rec");
        assert_eq!(result.signatures.len(), 1);
        assert!(
            result.signatures[0].label.starts_with("Record.Modify("),
            "label = {}",
            result.signatures[0].label
        );
    }

    #[test]
    fn a_bare_call_in_a_codeunit_has_no_implicit_rec() {
        let src = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Touch()\n    begin\n        Modify(\n    end;\n}\n";
        let parsed = al_syntax::AlParser::parse_quick(src);
        assert!(implicit_rec_signature(
            &parsed.tree,
            src,
            Position {
                line: 4,
                character: 15
            },
            &record_builtin(),
            "Modify",
            0,
        )
        .is_none());
    }

    /// A `.` and `(` inside the string being typed were read as a receiver
    /// call (`3 (`), which skipped the same-file lookup.
    #[test]
    fn a_dot_and_paren_inside_the_string_argument_are_not_a_receiver() {
        let src = "codeunit 50100 X\n{\n    procedure Notify(Msg: Text)\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Notify('See p. 3 (\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/notify.al").expect("uri");
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let line = src.lines().nth(8).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 8,
                character: line.len() as u32,
            },
        )
        .expect("the local Notify signature");
        assert!(result.signatures[0].label.starts_with("Notify("));
        assert_eq!(result.active_parameter, Some(0));
    }

    #[test]
    fn signature_help_local_procedure_happy_path() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/sig.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let lines: Vec<&str> = SRC.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute("))
            .expect("call line present") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("expected signature help for local procedure");

        assert_eq!(result.signatures.len(), 1);
        let sig = &result.signatures[0];
        assert!(sig.label.starts_with("Compute("), "label = {}", sig.label);
        assert_eq!(sig.parameters.len(), 2, "params = {:?}", sig.parameters);
        assert_eq!(sig.parameters[0].label, "Amount: Decimal");
        assert_eq!(sig.parameters[1].label, "Factor: Integer");
        assert_eq!(result.active_parameter, Some(0));
        assert_eq!(result.active_signature, Some(0));
    }

    #[test]
    fn signature_help_tracks_active_parameter_after_comma() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/sig2.al").expect("uri");
        let src = "codeunit 50100 \"Sig CU\"\n{\n    procedure Compute(Amount: Decimal; Factor: Integer): Decimal\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Compute(100,\n    end;\n}\n";
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute(100,"))
            .expect("call line") as u32;
        // Cursor at end of `        Compute(100,`
        let col = lines[call_line as usize].chars().count() as u32;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("expected signature help");

        assert_eq!(
            result.active_parameter,
            Some(1),
            "one comma typed => second parameter active"
        );
    }

    #[test]
    fn signature_help_unknown_document_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/missing.al").expect("uri");
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(result.is_none(), "no document => None");
    }

    #[test]
    fn signature_help_not_in_call_context_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/nocall.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(result.is_none(), "not in a call => None");
    }

    #[test]
    fn signature_help_unknown_function_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/unknownfn.al").expect("uri");
        let src = "codeunit 50100 \"Sig CU\"\n{\n    procedure Run()\n    begin\n        NoSuchProcXYZ(\n    end;\n}\n";
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("NoSuchProcXYZ("))
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        );
        assert!(
            result.is_none(),
            "unknown function with no symbol/package/builtin match => None, got {:?}",
            result.map(|r| r.signatures.len())
        );
    }

    #[test]
    fn signature_help_line_out_of_range_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/oob.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 9999,
                character: 0,
            },
        );
        assert!(result.is_none(), "line past EOF => None");
    }

    #[test]
    fn signature_help_column_past_eol_clamps() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/clamp.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let lines: Vec<&str> = SRC.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute("))
            .expect("call line") as u32;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: 1000,
            },
        )
        .expect("clamped cursor still resolves the Compute( call");
        assert_eq!(result.signatures.len(), 1);
        assert!(result.signatures[0].label.starts_with("Compute("));
    }
}
