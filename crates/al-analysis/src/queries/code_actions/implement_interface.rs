//! Interface stub-generation source action.

use al_syntax::IdentifierText;
use std::collections::HashSet;
use url::Url;

use super::{detect_indent, quote_identifier_value, single_edit_ws};
use super::{CodeActionEntry, CodeActionKind, Range, TextEdit};
use al_workspace::Workspace;

/// [`source_action_implement_interface_in`] with the document's current text and tree, for tests.
#[cfg(test)]
pub(super) fn source_action_implement_interface(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Vec<CodeActionEntry> {
    let Some((_, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Vec::new();
    };
    let Some(cursor) = super::ActionCursor::at(text, range.start) else {
        return Vec::new();
    };
    source_action_implement_interface_in(workspace, uri, text, &tree, cursor.point)
}

pub(super) fn source_action_implement_interface_in(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    point: tree_sitter::Point,
) -> Vec<CodeActionEntry> {
    let root = tree.root_node();
    let source = text.as_bytes();
    let obj_node = match find_codeunit_at_point(root, source, point) {
        Some(n) => n,
        None => return Vec::new(),
    };

    let interface_names = extract_interface_names(obj_node, source);
    if interface_names.is_empty() {
        return Vec::new();
    }

    let existing_procs = collect_existing_procedures(obj_node, source);
    let Some(insert_at) = find_stub_insertion_point(obj_node, text) else {
        return Vec::new();
    };
    let object_indent = detect_indent(text, obj_node.start_position().row as u32);
    let indent = format!("{object_indent}    ");
    // A single-line object (`codeunit 50100 X { }`) has no line of its own for
    // the closing brace, so keep it on the same line after the stubs.
    let closing_prefix = if obj_node.start_position().row == obj_node.end_position().row {
        object_indent.as_str()
    } else {
        ""
    };

    let mut actions = Vec::new();

    for iface_name in &interface_names {
        let missing = collect_interface_methods(workspace, iface_name, &existing_procs);
        if missing.is_empty() {
            continue;
        }

        let mut stub_text = String::new();

        for method in &missing {
            stub_text.push('\n');
            stub_text.push_str(&indent);
            stub_text.push_str("procedure ");
            stub_text.push_str(&quote_identifier_value(&method.name));
            stub_text.push('(');

            let param_strs: Vec<String> = method
                .parameters
                .iter()
                .map(|p| {
                    let name = quote_identifier_value(&p.name);
                    if p.is_var {
                        format!("var {}: {}", name, p.type_name)
                    } else {
                        format!("{}: {}", name, p.type_name)
                    }
                })
                .collect();
            stub_text.push_str(&param_strs.join("; "));
            stub_text.push(')');

            if let Some(ref ret) = method.return_type {
                stub_text.push_str(": ");
                stub_text.push_str(ret);
            }

            stub_text.push('\n');

            stub_text.push_str(&indent);
            stub_text.push_str("begin\n");
            stub_text.push_str(&indent);
            stub_text.push_str("    Error('Not implemented');\n");
            stub_text.push_str(&indent);
            stub_text.push_str("end;\n");
        }
        stub_text.push_str(closing_prefix);

        let edit = TextEdit {
            range: Range {
                start: super::Position {
                    line: insert_at.0,
                    character: insert_at.1,
                },
                end: super::Position {
                    line: insert_at.0,
                    character: insert_at.1,
                },
            },
            new_text: stub_text,
        };

        actions.push(CodeActionEntry {
            title: format!("Implement interface '{}'", iface_name),
            kind: CodeActionKind::Refactor,
            edit: Some(single_edit_ws(uri, vec![edit])),
            is_preferred: false,
        });
    }

    actions
}

/// Depth cap for `extends` chains, so a malformed symbol set that makes two
/// interfaces extend each other cannot loop forever.
const MAX_INTERFACE_INHERITANCE_DEPTH: usize = 16;

// The symbol index and syntax tree use different parameter structs. Match both
// by ordered parameter types and passing modes, independent of parameter names
// and the spelling of a named return. Keep the original symbol for rendering.
type Signature = (String, Vec<ParameterKey>);

#[derive(Clone, PartialEq, Eq, Hash)]
struct ParameterKey {
    is_var: bool,
    ty: String,
    namespace: Option<String>,
}

// Short names in package metadata can match qualified source declarations
// and vice versa. This is deliberately not equality: an unresolved Entry
// could be either Sales.Entry or Stock.Entry, so don't insert either blindly.
fn may_match(a: &Signature, b: &Signature) -> bool {
    a.0 == b.0
        && a.1.len() == b.1.len()
        && a.1.iter().zip(&b.1).all(|(x, y)| {
            x.is_var == y.is_var
                && x.ty == y.ty
                && (x.namespace.is_none() || y.namespace.is_none() || x.namespace == y.namespace)
        })
}

fn signature<'a>(name: &str, parameters: impl Iterator<Item = (bool, &'a str)>) -> Signature {
    let parameters = parameters
        .map(|(is_var, ty)| {
            // Packages quote even bare object names. A dot inside a quoted
            // identifier belongs to the name, unlike a namespace separator.
            let ty = ty.trim();
            let (key, namespace) = match ty.split_once(char::is_whitespace) {
                Some((kind, rest))
                    if kind.eq_ignore_ascii_case("record")
                        || al_syntax::language_data::object_type_by_keyword(kind).is_some() =>
                {
                    let (namespace, subtype) = crate::resolution::type_text::split_last(rest, ".")
                        .map_or((None, rest), |(ns, name)| {
                            (Some(ns.trim().identifier_key()), name)
                        });
                    (
                        format!("{} {}", kind, subtype.trim().unquote_identifier()),
                        namespace,
                    )
                }
                _ => (ty.to_string(), None),
            };
            ParameterKey {
                is_var,
                ty: key.identifier_key(),
                namespace,
            }
        })
        .collect();
    (name.identifier_key(), parameters)
}

/// Collect every missing method an implementer must provide for `iface_name`,
/// including those inherited through `interface IB extends IA`.
///
/// Methods declared by the interface itself win over an inherited method with
/// the same signature (an override), and the result is ordered
/// most-derived-interface first so generated stubs read in declaration order.
fn collect_interface_methods(
    workspace: &Workspace,
    iface_name: &str,
    existing: &HashSet<Signature>,
) -> Vec<al_symbols::MethodSymbol> {
    let interfaces = workspace
        .symbols
        .get_by_kind(al_symbols::model::ObjectKind::Interface);

    let mut methods = Vec::new();
    let mut seen_methods = HashSet::new();
    let mut seen_interfaces = HashSet::new();
    let mut pending = vec![iface_name.to_string()];

    for _ in 0..MAX_INTERFACE_INHERITANCE_DEPTH {
        let mut next = Vec::new();
        for name in pending.drain(..) {
            let lower = name.identifier_key();
            if !seen_interfaces.insert(lower.clone()) {
                continue;
            }
            let Some(entry) = interfaces.iter().find(|e| e.name.identifier_key() == lower) else {
                continue;
            };
            for method in &entry.methods {
                // An incomplete package declaration cannot produce a valid stub.
                if method.name.trim().is_empty()
                    || method
                        .return_type
                        .as_deref()
                        .is_some_and(|ty| ty.trim().is_empty())
                    || method
                        .parameters
                        .iter()
                        .any(|p| p.name.trim().is_empty() || p.type_name.trim().is_empty())
                {
                    continue;
                }
                let key = signature(
                    &method.name,
                    method
                        .parameters
                        .iter()
                        .map(|p| (p.is_var, p.type_name.as_str())),
                );
                if seen_methods.insert(key.clone()) {
                    methods.push((key, method.clone()));
                }
            }
            // AL spells interface inheritance `interface IB extends IA`; some
            // symbol sources record it under `implements` instead.
            if let Some(base) = &entry.extends {
                next.push(base.clone());
            }
            next.extend(entry.implements.iter().cloned());
        }
        if next.is_empty() {
            break;
        }
        pending = next;
    }

    // A more specific spelling must preserve every explicit namespace.
    // (Sales.Entry, Entry) and (Entry, Stock.Entry) are incomparable.
    methods.retain(|(key, _)| {
        !seen_methods.iter().any(|other| {
            other != key
                && may_match(other, key)
                && key
                    .1
                    .iter()
                    .zip(&other.1)
                    .all(|(p, q)| p.namespace.is_none() || q.namespace.is_some())
        })
    });

    // Bind exact implementations first. Only unmatched declarations need
    // the conservative short-name fallback, or one implementation could
    // consume a second, distinct overload as well.
    let unmatched: Vec<_> = existing
        .iter()
        .filter(|decl| !methods.iter().any(|(key, _)| key == *decl))
        .collect();
    methods
        .into_iter()
        .filter_map(|(key, method)| {
            (!existing.contains(&key) && !unmatched.iter().any(|decl| may_match(decl, &key)))
                .then_some(method)
        })
        .collect()
}

fn find_codeunit_at_point<'a>(
    root: tree_sitter::Node<'a>,
    source: &[u8],
    point: tree_sitter::Point,
) -> Option<tree_sitter::Node<'a>> {
    for i in 0..root.child_count() {
        let child = root.child(i)?;
        if child.kind() != "object_declaration" {
            continue;
        }
        let ts_range = child.range();
        if point.row < ts_range.start_point.row || point.row > ts_range.end_point.row {
            continue;
        }
        let is_codeunit = child
            .child(0)
            .and_then(|kw| kw.utf8_text(source).ok())
            .map(al_syntax::language_data::implements_interface_kind)
            .unwrap_or(false);
        if is_codeunit {
            return Some(child);
        }
    }
    None
}

/// Extract interface names from the object declaration node.
///
/// Only the first name is inside the clause. The grammar emits each
/// subsequent comma and identifier as siblings before the object body.
fn extract_interface_names(obj_node: tree_sitter::Node, source: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = obj_node.walk();
    let mut in_list = false;
    for child in obj_node.children(&mut cursor) {
        let name = match child.kind() {
            "implements_clause" => {
                in_list = child
                    .child(0)
                    .and_then(|n| n.utf8_text(source).ok())
                    .is_some_and(|kw| kw.eq_ignore_ascii_case("implements"));
                if !in_list {
                    continue;
                }
                let mut parts = child.walk();
                let name = child.children(&mut parts).find(|n| n.kind() == "name");
                name
            }
            "comma" | "comment" => continue,
            "identifier" | "quoted_identifier" | "name" | "name_or_keyword" if in_list => {
                Some(child)
            }
            _ => {
                in_list = false;
                continue;
            }
        };
        if let Some(name) = name.and_then(|n| al_syntax::node_text_clean(n, source)) {
            names.push(name);
        }
    }
    names
}

fn collect_existing_procedures(obj_node: tree_sitter::Node, source: &[u8]) -> HashSet<Signature> {
    let mut procs = HashSet::new();
    // Iterative BFS/DFS to avoid stack overflow on deep trees.
    let mut stack = vec![obj_node];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "event_procedure_declaration"
        ) {
            // procedure_info only accepts ordinary procedures and triggers.
            // Both declaration forms expose the same parameter fields.
            if let (Some(name), Some(params)) = (
                node.child_by_field_name("name")
                    .and_then(|n| al_syntax::node_text_clean(n, source)),
                node.child_by_field_name("parameters"),
            ) {
                let mut cursor = params.walk();
                let parameters = params
                    .named_children(&mut cursor)
                    .filter(|n| n.kind() == "parameter")
                    .map(|p| {
                        let mut parts = p.walk();
                        let is_var = p.children(&mut parts).any(|n| n.kind() == "kw_var");
                        let ty = p
                            .child_by_field_name("type")
                            .and_then(|n| n.utf8_text(source).ok())
                            .unwrap_or_default();
                        (is_var, ty)
                    });
                procs.insert(signature(&name, parameters));
                continue;
            }
        }
        for i in (0..node.child_count()).rev() {
            if let Some(child) = node.child(i) {
                stack.push(child);
            }
        }
    }
    procs
}

/// Position (line, UTF-16 column) immediately *before* the object's closing
/// brace.
///
/// The old implementation returned only the closing brace's row and the edit
/// inserted at column 0 of that row. For a single-line object like
/// `codeunit 50100 X { }` — where the closing brace shares the declaration row
/// — that put the stubs *before* the declaration, producing invalid AL.
/// Anchoring on the brace column is correct for both layouts.
fn find_stub_insertion_point(obj_node: tree_sitter::Node, text: &str) -> Option<(u32, u32)> {
    let end = obj_node.end_position();
    let line = text.lines().nth(end.row)?;
    // The object node ends immediately after its closing `}`.
    if let Some(brace_byte) = end.column.checked_sub(1) {
        if line.as_bytes().get(brace_byte) == Some(&b'}') {
            return Some((
                end.row as u32,
                al_syntax::byte_col_to_utf16_col(line, brace_byte),
            ));
        }
    }
    // Unterminated object (parse error): append at the end of the last line
    // rather than corrupting the declaration.
    Some((
        end.row as u32,
        al_syntax::byte_col_to_utf16_col(line, line.len()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::code_actions::source_actions;
    use al_symbols::{ObjectKind, SymbolEntry};
    use al_workspace::Workspace;
    use url::Url;

    fn open_doc(ws: &al_workspace::Workspace, uri: &url::Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    fn make_interface_entry(name: &str, methods: Vec<al_symbols::MethodSymbol>) -> SymbolEntry {
        make_interface_entry_extending(name, None, methods)
    }

    fn make_interface_entry_extending(
        name: &str,
        extends: Option<&str>,
        methods: Vec<al_symbols::MethodSymbol>,
    ) -> SymbolEntry {
        SymbolEntry {
            synthetic: false,
            kind: ObjectKind::Interface,
            id: 0,
            name: name.to_string(),
            extends: extends.map(str::to_string),
            extends_app_id: None,
            implements: Vec::new(),
            package: String::new(),
            namespace: String::new(),
            methods,
            fields: Vec::new(),
            controls: Vec::new(),
            enum_values: Vec::new(),
            keys: Vec::new(),
            properties: Vec::new(),
            permissions: Vec::new(),
            variables: Vec::new(),
            data_item_tables: Vec::new(),
            external_types: Vec::new(),
        }
    }

    fn make_method(
        name: &str,
        params: Vec<al_symbols::ParameterSymbol>,
        return_type: Option<&str>,
    ) -> al_symbols::MethodSymbol {
        al_symbols::MethodSymbol {
            name: name.to_string(),
            parameters: params,
            return_type: return_type.map(|s| s.to_string()),
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    fn make_param(name: &str, type_name: &str, is_var: bool) -> al_symbols::ParameterSymbol {
        al_symbols::ParameterSymbol {
            name: name.to_string(),
            type_name: type_name.to_string(),
            is_var,
        }
    }

    #[test]
    fn implement_interface_offered_for_codeunit_with_implements() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_interface_entry(
            "IMyInterface",
            vec![
                make_method(
                    "DoSomething",
                    vec![make_param("Input", "Text", false)],
                    None,
                ),
                make_method("GetValue", vec![], Some("Integer")),
            ],
        )]);

        let al_code = r#"codeunit 50100 "My Codeunit" implements IMyInterface
{
}
"#;
        let uri = Url::parse("file:///test/Impl.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 10,
            },
            end: super::super::Position {
                line: 0,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let impl_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Implement interface"))
            .collect();

        assert!(
            !impl_actions.is_empty(),
            "Should offer 'Implement interface' action"
        );
        assert!(impl_actions[0].title.contains("IMyInterface"));

        let edit = impl_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;

        assert!(
            new_text.contains("procedure DoSomething"),
            "Should have DoSomething stub"
        );
        assert!(new_text.contains("Input: Text"), "Should have parameter");
        assert!(
            new_text.contains("procedure GetValue"),
            "Should have GetValue stub"
        );
        assert!(new_text.contains(": Integer"), "Should have return type");
        assert!(
            new_text.contains("Error('Not implemented')"),
            "Should have Error placeholder"
        );
    }

    #[test]
    fn implement_interface_skips_already_implemented_methods() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_interface_entry(
            "IMyInterface",
            vec![
                make_method("DoSomething", vec![], None),
                make_method("GetValue", vec![], Some("Integer")),
            ],
        )]);

        let al_code = r#"codeunit 50100 "My Codeunit" implements IMyInterface
{
    procedure DoSomething()
    begin
        Message('Already done');
    end;
}
"#;
        let uri = Url::parse("file:///test/Impl.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 10,
            },
            end: super::super::Position {
                line: 0,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let impl_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Implement interface"))
            .collect();

        assert!(
            !impl_actions.is_empty(),
            "Should still offer action for remaining methods"
        );

        let edit = impl_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;

        assert!(
            !new_text.contains("procedure DoSomething"),
            "Should skip existing method"
        );
        assert!(
            new_text.contains("procedure GetValue"),
            "Should generate missing method"
        );
    }

    #[test]

    fn implement_interface_not_offered_when_all_methods_present() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_interface_entry(
            "IMyInterface",
            vec![make_method("DoSomething", vec![], None)],
        )]);

        let al_code = r#"codeunit 50100 "My Codeunit" implements IMyInterface
{
    procedure DoSomething()
    begin
        Message('Done');
    end;
}
"#;
        let uri = Url::parse("file:///test/Impl.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 10,
            },
            end: super::super::Position {
                line: 0,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let impl_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Implement interface"))
            .collect();

        assert!(
            impl_actions.is_empty(),
            "Should NOT offer when all methods already exist"
        );
    }

    #[test]

    fn implement_interface_not_offered_for_non_implementing_codeunit() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    begin
        Message('Hello');
    end;
}
"#;
        let uri = Url::parse("file:///test/NoImpl.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 10,
            },
            end: super::super::Position {
                line: 0,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let impl_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Implement interface"))
            .collect();

        assert!(
            impl_actions.is_empty(),
            "Should NOT offer for codeunits without implements"
        );
    }

    #[test]
    fn implement_interface_handles_var_parameters() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_interface_entry(
            "IProcessor",
            vec![make_method(
                "Process",
                vec![
                    make_param("Input", "Text", false),
                    make_param("Output", "Text", true),
                ],
                Some("Boolean"),
            )],
        )]);

        let al_code = r#"codeunit 50100 "My Processor" implements IProcessor
{
}
"#;
        let uri = Url::parse("file:///test/Proc.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 10,
            },
            end: super::super::Position {
                line: 0,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let impl_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Implement interface"))
            .collect();

        assert!(!impl_actions.is_empty());

        let edit = impl_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;

        assert!(
            new_text.contains("var Output: Text"),
            "Should include var modifier"
        );
        assert!(
            new_text.contains("Input: Text"),
            "Should include non-var param"
        );
        assert!(new_text.contains(": Boolean"), "Should include return type");
    }

    fn cursor(line: u32, character: u32) -> Range {
        Range {
            start: super::super::Position { line, character },
            end: super::super::Position { line, character },
        }
    }

    /// `find_stub_insertion_line` returned only the closing brace's row and the
    /// edit inserted at column 0, so a single-line object had its stubs placed
    /// *before* the declaration.
    #[test]
    fn implement_interface_on_single_line_object_produces_valid_al() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_interface_entry(
            "IMyInterface",
            vec![make_method("DoSomething", vec![], None)],
        )]);

        let al_code = "codeunit 50100 X implements IMyInterface { }\n";
        let uri = Url::parse("file:///test/ImplSingleLine.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let actions = source_action_implement_interface(&ws, &uri, al_code, cursor(0, 10));
        let action = actions
            .iter()
            .find(|a| a.title.contains("Implement interface"))
            .expect("action offered for single-line object");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            action,
            "implement_interface single line",
        );
        assert!(
            updated.starts_with("codeunit 50100 X implements IMyInterface {"),
            "declaration must stay first: {updated}"
        );
        assert!(updated.contains("procedure DoSomething()"), "{updated}");
    }

    #[test]
    fn implement_interface_multi_line_edit_reparses_cleanly() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_interface_entry(
            "IMyInterface",
            vec![
                make_method(
                    "DoSomething",
                    vec![make_param("Input", "Text", false)],
                    None,
                ),
                make_method("GetValue", vec![], Some("Integer")),
            ],
        )]);

        let al_code = "codeunit 50100 \"My Codeunit\" implements IMyInterface\n{\n}\n";
        let uri = Url::parse("file:///test/ImplMultiLine.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let actions = source_action_implement_interface(&ws, &uri, al_code, cursor(0, 10));
        let action = actions
            .iter()
            .find(|a| a.title.contains("Implement interface"))
            .expect("action offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            action,
            "implement_interface multi line",
        );
        assert!(
            updated.contains("procedure DoSomething(Input: Text)"),
            "{updated}"
        );
        assert!(
            updated.contains("procedure GetValue(): Integer"),
            "{updated}"
        );
    }

    /// Methods inherited via `interface IB extends IA` must be stubbed too.
    #[test]
    fn implement_interface_includes_base_interface_methods() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            make_interface_entry("IBase", vec![make_method("BaseMethod", vec![], None)]),
            make_interface_entry_extending(
                "IDerived",
                Some("IBase"),
                vec![make_method("DerivedMethod", vec![], None)],
            ),
        ]);

        let al_code = "codeunit 50100 X implements IDerived\n{\n}\n";
        let uri = Url::parse("file:///test/ImplInherit.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let actions = source_action_implement_interface(&ws, &uri, al_code, cursor(0, 10));
        let action = actions
            .iter()
            .find(|a| a.title.contains("IDerived"))
            .expect("action offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            action,
            "implement_interface inheritance",
        );
        assert!(updated.contains("procedure DerivedMethod()"), "{updated}");
        assert!(
            updated.contains("procedure BaseMethod()"),
            "inherited method must be stubbed: {updated}"
        );
    }

    /// Names that are not bare AL identifiers must be quoted in the stub.
    #[test]
    fn implement_interface_quotes_names_that_need_quoting() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_interface_entry(
            "IQuoted",
            vec![make_method(
                "Post Document",
                vec![make_param("Sales Header", "Record \"Sales Header\"", true)],
                None,
            )],
        )]);

        let al_code = "codeunit 50100 X implements IQuoted\n{\n}\n";
        let uri = Url::parse("file:///test/ImplQuoted.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let actions = source_action_implement_interface(&ws, &uri, al_code, cursor(0, 10));
        let action = actions
            .iter()
            .find(|a| a.title.contains("IQuoted"))
            .expect("action offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            action,
            "implement_interface quoting",
        );
        assert!(
            updated.contains(
                "procedure \"Post Document\"(var \"Sales Header\": Record \"Sales Header\")"
            ),
            "{updated}"
        );
    }

    #[test]
    fn implement_interface_preserves_overloads_and_shared_methods_on_reapply() {
        let ws = Workspace::new();
        let shared = make_method("Shared", vec![], None);
        let text = make_method(
            "Run Job",
            vec![make_param("New Value", "Text", true)],
            Some("Boolean"),
        );
        ws.symbols.add_entries(&[
            make_interface_entry(
                "Base Contract",
                vec![
                    make_method("Run Job", vec![make_param("Value", "Integer", false)], None),
                    make_method("Run Job", vec![make_param("JobDate", "Date", false)], None),
                    make_method(
                        "Run Job",
                        vec![make_param("Old Name", "Text", true)],
                        Some("Boolean"),
                    ),
                    shared.clone(),
                ],
            ),
            make_interface_entry_extending(
                "My Contract",
                Some("Base Contract"),
                vec![text, make_method("Run Job", vec![], None)],
            ),
            make_interface_entry(
                "IOther",
                vec![
                    shared,
                    make_method("Extra", vec![], None),
                    make_method("Incomplete", vec![make_param("Arg", "", false)], None),
                ],
            ),
        ]);
        let source = r#"codeunit 50100 Demo implements "My Contract", IOther
{
    procedure "RUN JOB"(Arg: integer)
    begin
    end;
}
"#;
        let uri = Url::parse("file:///test/Overloaded.al").unwrap();
        let actions = |source: &str| {
            open_doc(&ws, &uri, source);
            source_action_implement_interface(&ws, &uri, source, cursor(0, 10))
        };
        let first = actions(source);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].title, "Implement interface 'My Contract'");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            source,
            &first[0],
            "overloads",
        );
        assert!(
            updated.contains(r#"procedure "Run Job"(var "New Value": Text): Boolean"#),
            "{updated}"
        );
        assert!(
            updated.contains(r#"procedure "Run Job"(JobDate: Date)"#),
            "{updated}"
        );
        assert!(updated.contains(r#"procedure "Run Job"()"#), "{updated}");
        assert_eq!(updated.matches("procedure ").count(), 5, "{updated}");
        let remaining = actions(&updated);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "Implement interface 'IOther'");
        let complete = super::super::test_support::assert_action_applies_cleanly(
            &updated,
            &remaining[0],
            "shared method",
        );
        assert_eq!(
            complete.matches("procedure Shared()").count(),
            1,
            "{complete}"
        );
        assert_eq!(
            complete.matches("procedure Extra()").count(),
            1,
            "{complete}"
        );
        assert!(!complete.contains("Incomplete"), "{complete}");
        assert!(actions(&complete).is_empty(), "{complete}");
    }

    #[test]
    fn implement_interface_matches_quoted_subtypes_and_named_returns() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_interface_entry(
            "IRead",
            vec![
                make_method(
                    "ReadValue",
                    vec![make_param("InputRecord", r#"Record "Customer""#, false)],
                    Some("Boolean"),
                ),
                make_method(
                    "ReadValue",
                    vec![make_param("InputRecord", r#"Record "Other Record""#, false)],
                    Some("Boolean"),
                ),
            ],
        )]);
        let source = r#"codeunit 50100 Demo implements IRead
{
    procedure ReadValue(Input: Record Customer) Success: Boolean
    begin
    end;
}
"#;
        let uri = Url::parse("file:///test/NamedReturn.al").unwrap();
        open_doc(&ws, &uri, source);
        let actions = source_action_implement_interface(&ws, &uri, source, cursor(0, 10));
        assert_eq!(actions.len(), 1);
        let updated = super::super::test_support::assert_action_applies_cleanly(
            source,
            &actions[0],
            "record overload",
        );
        assert_eq!(
            updated.matches("procedure ReadValue").count(),
            2,
            "{updated}"
        );
        assert!(
            updated.contains(r#"procedure ReadValue(InputRecord: Record "Other Record"): Boolean"#),
            "{updated}"
        );
        open_doc(&ws, &uri, &updated);
        assert!(source_action_implement_interface(&ws, &uri, &updated, cursor(0, 10)).is_empty());
    }

    #[test]
    fn implement_interface_distinguishes_namespaces_but_avoids_ambiguous_short_names() {
        let ws = Workspace::new();
        let run = |ty| make_method("Run", vec![make_param("JobArg", ty, false)], None);
        ws.symbols.add_entries(&[
            make_interface_entry(
                "IProbe",
                vec![
                    run("Record Entry"),
                    run("Record Sales.Entry"),
                    run("Record Stock.Entry"),
                ],
            ),
            make_interface_entry("IShort", vec![run(r#"Record "Entry""#)]),
        ]);
        let uri = Url::parse("file:///test/Namespaces.al").unwrap();
        let actions = |source: &str| {
            open_doc(&ws, &uri, source);
            source_action_implement_interface(&ws, &uri, source, cursor(0, 10))
        };
        let empty = "codeunit 50100 Demo implements IProbe { }";
        let updated = super::super::test_support::assert_action_applies_cleanly(
            empty,
            &actions(empty)[0],
            "qualified overloads",
        );
        assert_eq!(updated.matches("procedure Run(").count(), 2, "{updated}");
        for name in ["Sales.Entry", "Stock.Entry"] {
            assert_eq!(
                updated
                    .matches(&format!("procedure Run(JobArg: Record {name})"))
                    .count(),
                1,
                "{updated}"
            );
        }
        assert!(actions(&updated).is_empty());
        let partial = r#"codeunit 50100 Demo implements IProbe
{
    procedure Run(Arg: Record Sales."Entry")
    begin
    end;
}
"#;
        let complete = super::super::test_support::assert_action_applies_cleanly(
            partial,
            &actions(partial)[0],
            "one qualified overload",
        );
        assert_eq!(complete.matches("procedure Run(").count(), 2, "{complete}");
        assert!(complete.contains("procedure Run(JobArg: Record Stock.Entry)"));
        assert!(actions(&complete).is_empty());
        assert!(actions(&partial.replace(r#"Sales."Entry""#, "Entry")).is_empty());
        assert!(actions(&partial.replace("IProbe", "IShort")).is_empty());
    }

    #[test]
    fn implement_interface_keeps_crossed_qualifications_independent() {
        let ws = Workspace::new();
        let run = |a, b| {
            make_method(
                "Run",
                vec![make_param("A", a, false), make_param("B", b, false)],
                None,
            )
        };
        let mut contract = make_interface_entry(
            "IProbe",
            vec![
                run("Record Sales.Entry", "Record Entry"),
                run("Record Entry", "Record Stock.Entry"),
            ],
        );
        contract.namespace = "Ledger".into();
        let table = |id, namespace: &str| {
            let mut entry = make_interface_entry("Entry", vec![]);
            entry.kind = ObjectKind::Table;
            entry.namespace = namespace.into();
            entry.id = id;
            entry
        };
        ws.symbols.add_entries(&[
            contract,
            table(50101, "Ledger"),
            table(50102, "Sales"),
            table(50103, "Stock"),
        ]);
        let uri = Url::parse("file:///test/Crossed.al").unwrap();
        let actions = |source: &str| {
            open_doc(&ws, &uri, source);
            source_action_implement_interface(&ws, &uri, source, cursor(1, 10))
        };
        let empty = "namespace Ledger;\ncodeunit 50100 Demo implements IProbe\n{\n}\n";
        let offered = actions(empty);
        let (_, tree) = al_source::parsing::get_or_parse(&ws.documents, &uri).unwrap();
        let symbols = crate::queries::source_symbols(&ws, &uri, &tree, empty);
        assert_eq!(
            crate::resolution::workspace_objects::object_namespace(
                &ws, &symbols, "Entry", "Record"
            ),
            Some("Ledger")
        );
        let first = "procedure Run(A: Record Sales.Entry; B: Record Entry)";
        let second = "procedure Run(A: Record Entry; B: Record Stock.Entry)";
        let apply = |source: &str, actions: &[CodeActionEntry]| {
            assert_eq!(actions.len(), 1);
            let updated = super::super::test_support::assert_action_applies_cleanly(
                source,
                &actions[0],
                "crossed qualifications",
            );
            for header in [first, second] {
                assert_eq!(updated.matches(header).count(), 1, "{updated}");
            }
            updated
        };
        let complete = apply(empty, &offered);
        assert!(actions(&complete).is_empty());
        for header in [first, second] {
            let partial = empty.replace('}', &format!("    {header}\n    begin\n    end;\n}}"));
            let complete = apply(&partial, &actions(&partial));
            assert!(actions(&complete).is_empty());
        }
    }

    #[test]
    fn implement_interface_escapes_decoded_quotes_once() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_interface_entry(
            "IProbe",
            vec![make_method(
                r#"Post "Now""#,
                vec![make_param(r#""Input""#, "Integer", false)],
                None,
            )],
        )]);
        let uri = Url::parse("file:///test/Quotes.al").unwrap();
        let source = "codeunit 50100 Demo implements IProbe { }";
        open_doc(&ws, &uri, source);
        let actions = source_action_implement_interface(&ws, &uri, source, cursor(0, 10));
        let updated = super::super::test_support::assert_action_applies_cleanly(
            source,
            &actions[0],
            "decoded names",
        );
        assert!(
            updated.contains(r#"procedure "Post ""Now"""("""Input""": Integer)"#),
            "{updated}"
        );
        open_doc(&ws, &uri, &updated);
        assert!(source_action_implement_interface(&ws, &uri, &updated, cursor(0, 10)).is_empty());
    }

    #[test]
    fn quote_identifier_value_leaves_bare_names_alone() {
        assert_eq!(quote_identifier_value("DoSomething"), "DoSomething");
        assert_eq!(quote_identifier_value("_private1"), "_private1");
        assert_eq!(quote_identifier_value("Post Document"), "\"Post Document\"");
        // A keyword must be quoted to be usable as a member name.
        assert_eq!(quote_identifier_value("Begin"), "\"Begin\"");
    }
}
