//! Inlay hints query.
//!
//! Parameter names follow the same receiver, scope and overload rules as
//! signature help, including the type of the final argument when available.
//!
//! Also provides return type hints for procedure declarations when
//! `al.inlayhints.returnTypes` is enabled.

use super::{
    call_context::{argument_expressions, CallContext},
    signature,
};
use al_syntax::{
    context::{call_site_from_arguments, call_site_with_tree},
    IdentifierText,
};
use url::Url;

use crate::queries::{AlInlayHint, AlInlayHintKind, AlInlayHintLabel, Position, Range};
use al_workspace::{Workspace, WorkspaceStateError};

/// Returns transport-agnostic `AlInlayHint` values; al-lsp converts at the boundary.
pub fn inlay_hints(
    workspace: &Workspace,
    uri: &Url,
    range: Range,
) -> Result<Option<Vec<AlInlayHint>>, String> {
    let config = match workspace.config.try_read() {
        Ok(config) => config.inlay_hints.clone(),
        Err(_) if !workspace.documents.contains(uri) => return Ok(None),
        Err(_) => return Err("workspace configuration is currently unavailable".into()),
    };
    inlay_hints_with_config(workspace, uri, range, &config)
}

/// Use a single settings snapshot for the request. Async callers can wait for
/// an update without holding a configuration lock while analyzing the file.
pub fn inlay_hints_with_config(
    workspace: &Workspace,
    uri: &Url,
    range: Range,
    config: &al_project::config::InlayHintConfig,
) -> Result<Option<Vec<AlInlayHint>>, String> {
    if (!config.parameter_names && !config.return_types) || !in_requested_range(&range, range.start)
    {
        return Ok(None);
    }
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(None);
    };
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut site = CallContext::new(workspace, uri, &text, &tree, Position::default());
    let mut hints = Vec::new();

    if config.parameter_names {
        collect_inlay_hints(&mut site, &range, &mut hints).map_err(|error| error.to_string())?;
    }

    if config.return_types {
        collect_return_type_hints(root, source, site.resolver.line_index(), &range, &mut hints);
    }

    if hints.is_empty() {
        Ok(None)
    } else {
        // In document order, so a page of them (`--limit`) is the first N.
        hints.sort_by_key(|hint| (hint.position.line, hint.position.character));
        Ok(Some(hints))
    }
}

// LSP ranges are half-open. A call can span several viewports, so check
// each hint's UTF-16 anchor independently of the coarse tree traversal.
fn in_requested_range(range: &Range, position: Position) -> bool {
    let key = |p: Position| (p.line, p.character);
    (key(range.start)..key(range.end)).contains(&key(position))
}

/// Jump past siblings that end before the viewport. Reuse a single
/// tree cursor rather than allocating a walk for every token in the file.
fn nodes_in_rows<'a>(
    root: tree_sitter::Node<'a>,
    range: &Range,
) -> impl Iterator<Item = tree_sitter::Node<'a>> + 'a {
    let first = tree_sitter::Point::new(range.start.line as usize, 0);
    let last = range
        .end
        .line
        .saturating_sub(u32::from(range.end.character == 0)) as usize;
    let mut cursor = root.walk();
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        if node.child_count() != 0 {
            cursor.reset(node);
            let found = if node.start_position().row < first.row {
                cursor.goto_first_child_for_point(first).is_some()
            } else {
                cursor.goto_first_child()
            };
            if found {
                loop {
                    let child = cursor.node();
                    if child.start_position().row > last {
                        break;
                    }
                    if child.is_named() {
                        stack.push(child);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        Some(node)
    })
}

// Tree-sitter can skip an extra comma or insert a zero-width expression.
// The standard argument iterator then loses slot alignment. Use the same
// intact prefix for overload selection and labels, even in a narrow viewport.
fn hint_arguments<'tree: 'cursor, 'cursor>(
    args: tree_sitter::Node<'tree>,
    cursor: &'cursor mut tree_sitter::TreeCursor<'tree>,
) -> impl Iterator<Item = tree_sitter::Node<'tree>> + 'cursor {
    let mut limit = args.end_byte();
    let mut node = args;
    while node.has_error() {
        let mut walk = node.walk();
        let Some(child) = node.children(&mut walk).find(|child| child.has_error()) else {
            break;
        };
        if child.kind() != "expression_list" {
            limit = child.start_byte();
            break;
        }
        node = child;
    }
    argument_expressions(args, cursor).take_while(move |arg| {
        !arg.has_error() && !arg.byte_range().is_empty() && arg.end_byte() <= limit
    })
}

// A gap ends reliable labels, but commas still rule out shorter overloads.
// Use the AL scanner to exclude commas in nested calls, strings and comments.
fn recovered_slot_count(
    site: &CallContext<'_>,
    args: tree_sitter::Node<'_>,
    before_name_len: usize,
) -> Option<usize> {
    let close = args.child(args.child_count().checked_sub(1)?)?;
    if close.kind() != ")" {
        return None;
    }
    let full = call_site_with_tree(&site.text[..close.start_byte()], Some(site.tree))?;
    (full.before_name.len() == before_name_len).then_some(full.previous_arguments.len() + 1)
}

fn collect_inlay_hints(
    site: &mut CallContext<'_>,
    range: &Range,
    hints: &mut Vec<AlInlayHint>,
) -> Result<(), WorkspaceStateError> {
    let builtins = signature::builtin_types(site.workspace)?;
    site.use_document_symbols();
    let lines = site.resolver.line_index();
    for args in nodes_in_rows(site.tree.root_node(), range).filter(|n| n.kind() == "argument_list")
    {
        // Empty calls have no hint anchor. Avoid resolving the receiver,
        // loading its methods and constructing labels for these.
        if args.named_child_count() == 0 {
            continue;
        }
        let Some(mut call) = call_site_from_arguments(args, site.text) else {
            continue;
        };
        let start = args.start_position();
        site.position = Position {
            line: start.row as u32,
            character: al_syntax::byte_col_to_utf16_col(lines.line(start.row), start.column),
        };
        // Only these record methods change their parameter names with
        // the field or slot. Ask signature help at the last argument, so
        // TestField can distinguish ErrorInfo and SetFilter can expand.
        let name = call.name.unquote_identifier();
        if name.is_identifier("TestField") || name.is_identifier("SetFilter") {
            let mut cursor = args.walk();
            let mut values = hint_arguments(args, &mut cursor);
            let Some(first) = values.next() else { continue };
            call.first_argument = &site.text[first.byte_range()];
            call.active_parameter = values.count() as u32;
        }
        let Some(help) = signature::help_at(site, &call, Some(&builtins)) else {
            continue;
        };
        let chosen = if help.signatures.len() == 1 {
            0
        } else {
            let mut arguments: Vec<_> = hint_arguments(args, &mut args.walk())
                .map(|expression| expression.byte_range())
                .collect();
            if args.has_error() {
                if let Some(slots) = recovered_slot_count(site, args, call.before_name.len()) {
                    // Empty ranges are unknown arguments to the shared scorer.
                    let end = args.end_byte();
                    arguments.resize(arguments.len().max(slots), end..end);
                }
            }
            site.completed_signature(&arguments, &help.signatures)
                .unwrap_or(help.active_signature.unwrap_or(0) as usize)
        };
        // Pair with the real expressions below. A repeated parameter may
        // supply many hints without growing the signature or its label.
        let signature = &help.signatures[chosen];
        let names = (0..).map_while(|i| signature.parameter_at(i).map(|p| p.name.as_str()));
        add_parameter_hints(args, lines, names, range, hints);
    }
    Ok(())
}

fn collect_return_type_hints(
    root: tree_sitter::Node<'_>,
    source: &[u8],
    lines: &al_syntax::SourceLines<'_>,
    range: &Range,
    hints: &mut Vec<AlInlayHint>,
) {
    for node in nodes_in_rows(root, range) {
        let kind = node.kind();
        if kind == "procedure_declaration"
            || kind == "trigger_declaration"
            || kind == "event_procedure_declaration"
        {
            if let Some(rt_node) = node.child_by_field_name("return_type") {
                if let Ok(rt_text) = rt_node.utf8_text(source) {
                    let rt_text = rt_text.trim();
                    if !rt_text.is_empty() {
                        // Place the hint at the end of the parameter list (closing paren).
                        // Fall back to the name-node end position if no parameter node exists.
                        let hint_pos = node
                            .child_by_field_name("parameters")
                            .map(|p| Position {
                                line: p.end_position().row as u32,
                                character: al_syntax::byte_col_to_utf16_col(
                                    lines.line(p.end_position().row),
                                    p.end_position().column,
                                ),
                            })
                            .or_else(|| {
                                node.child_by_field_name("name").map(|n| Position {
                                    line: n.end_position().row as u32,
                                    character: al_syntax::byte_col_to_utf16_col(
                                        lines.line(n.end_position().row),
                                        n.end_position().column,
                                    ),
                                })
                            });

                        if let Some(pos) = hint_pos {
                            if in_requested_range(range, pos) {
                                hints.push(AlInlayHint {
                                    position: pos,
                                    label: AlInlayHintLabel::String(format!(": {rt_text}")),
                                    kind: Some(AlInlayHintKind::Type),
                                    padding_left: Some(true),
                                    padding_right: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

fn add_parameter_hints<'a>(
    arg_list: tree_sitter::Node<'_>,
    lines: &al_syntax::SourceLines<'_>,
    param_names: impl IntoIterator<Item = &'a str>,
    range: &Range,
    hints: &mut Vec<AlInlayHint>,
) {
    for (child, name) in hint_arguments(arg_list, &mut arg_list.walk()).zip(param_names) {
        let start = child.start_position();
        let position = Position {
            line: start.row as u32,
            character: al_syntax::byte_col_to_utf16_col(lines.line(start.row), start.column),
        };
        if !in_requested_range(range, position) {
            continue;
        }
        hints.push(AlInlayHint {
            position,
            label: AlInlayHintLabel::String(format!("{name}:")),
            kind: Some(AlInlayHintKind::Parameter),
            padding_left: None,
            padding_right: Some(true),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;

    fn full_range() -> Range {
        Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 999,
                character: 0,
            },
        }
    }

    fn parse(src: &str) -> (String, tree_sitter::Tree) {
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        (src.to_string(), result.tree)
    }

    #[test]
    fn return_type_hint_for_boolean_procedure() {
        let src = r#"codeunit 50100 Test
{
    procedure IsValid(Customer: Record Customer): Boolean
    begin
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let mut hints = Vec::new();
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &full_range(),
            &mut hints,
        );

        assert_eq!(
            hints.len(),
            1,
            "Expected one return type hint, got: {hints:?}"
        );
        let h = &hints[0];
        assert_eq!(h.kind, Some(AlInlayHintKind::Type));
        let AlInlayHintLabel::String(s) = &h.label;
        assert_eq!(s, ": Boolean");
    }

    #[test]
    fn return_type_walker_skips_node_ending_on_row_before_range() {
        // The procedure spans rows 2..=4 (end_position().row == 5, exclusive).
        // Requesting a range starting at line 5 must skip the procedure subtree
        // entirely: tree-sitter's end row is exclusive, so a `<` boundary check
        // would wrongly descend into a node that occupies only rows up to 4.
        let src =
            "codeunit 50100 Test\n{\n    procedure IsValid(): Boolean\n    begin\n    end;\n}";
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let range = Range {
            start: Position {
                line: 5,
                character: 0,
            },
            end: Position {
                line: 5,
                character: 1,
            },
        };
        let mut hints = Vec::new();
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &range,
            &mut hints,
        );
        assert!(
            hints.is_empty(),
            "procedure ending before the range must yield no hints, got: {hints:?}"
        );
    }

    #[test]
    fn no_hint_for_void_procedure() {
        let src = r#"codeunit 50100 Test
{
    procedure DoWork()
    begin
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let mut hints = Vec::new();
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &full_range(),
            &mut hints,
        );

        assert!(
            hints.is_empty(),
            "Void procedure should not get return type hint"
        );
    }

    #[test]
    fn return_type_hint_with_record_type() {
        let src = r#"codeunit 50100 Test
{
    procedure GetHeader(No: Code[20]): Record "Sales Header"
    begin
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let mut hints = Vec::new();
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &full_range(),
            &mut hints,
        );

        assert_eq!(hints.len(), 1);
        let AlInlayHintLabel::String(s) = &hints[0].label;
        assert!(s.contains("Record"), "Expected Record in hint: {s}");
    }

    #[test]
    fn multiple_procedures_only_returning_ones_get_hints() {
        let src = r#"codeunit 50100 Test
{
    procedure GetCount(): Integer
    begin
    end;

    procedure DoWork()
    begin
    end;

    procedure GetName(): Text[50]
    begin
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let mut hints = Vec::new();
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &full_range(),
            &mut hints,
        );

        assert_eq!(
            hints.len(),
            2,
            "Expected 2 hints (Integer + Text), got: {hints:?}"
        );
    }

    #[test]
    fn range_filter_excludes_out_of_range_procedures() {
        let src = r#"codeunit 50100 Test
{
    procedure First(): Integer
    begin
    end;

    procedure Second(): Boolean
    begin
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let mut hints = Vec::new();
        // Only the first few lines — First() is at line 2, Second() is at line 7
        let narrow_range = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 3,
                character: 0,
            },
        };
        collect_return_type_hints(
            tree.root_node(),
            source,
            &al_syntax::SourceLines::new(source),
            &narrow_range,
            &mut hints,
        );

        assert_eq!(
            hints.len(),
            1,
            "Expected only First() hint in narrow range, got: {hints:?}"
        );
    }

    /// Walk `tree` and return the first `argument_list` node, so tests can
    /// drive `parsed_call` / `add_parameter_hints` against a real call
    /// site.
    fn first_arg_list<'t>(root: tree_sitter::Node<'t>) -> Option<tree_sitter::Node<'t>> {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == "argument_list" {
                return Some(node);
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        None
    }

    fn parameter_labels(src: &str) -> Vec<String> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///Test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        inlay_hints(&ws, &uri, full_range())
            .unwrap()
            .unwrap_or_default()
            .into_iter()
            .filter(|hint| hint.kind == Some(AlInlayHintKind::Parameter))
            .map(|hint| {
                let AlInlayHintLabel::String(label) = hint.label;
                label
            })
            .collect()
    }

    #[test]
    fn parameter_lookup_reports_poisoned_builtins() {
        let source = "codeunit 50100 Test { procedure Caller() begin Unknown(1); end; }";
        let (text, tree) = parse(source);
        let ws = Workspace::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ws.builtins.write().expect("builtins write lock");
            panic!("poison builtins for test");
        }));
        let uri = Url::parse("file:///Test.al").unwrap();
        let mut site = CallContext::new(&ws, &uri, &text, &tree, Position::default());
        let error = collect_inlay_hints(&mut site, &full_range(), &mut Vec::new()).unwrap_err();
        assert!(matches!(
            error,
            WorkspaceStateError::Poisoned {
                component: "builtins"
            }
        ));
    }

    #[test]
    fn recovered_arguments_do_not_shift_or_invent_parameter_hints() {
        let src = r#"codeunit 50100 Probe
{
    procedure Caller()
    begin
        Pick('😀', 2);
        Pick(
            '😀',
            true);
        Pick(, 2);
        Trio(1, , 3);
        Trio(1, 2, );
        Trio(1, 2, 3);
    end;
    procedure Pick(Title: Text; Count: Integer)
    begin end;
    procedure Pick(CaptionText: Text; Enabled: Boolean)
    begin end;
    procedure Trio(First: Integer; Second: Integer; Third: Integer)
    begin end;
}"#;
        let ws = Workspace::new();
        let uri = Url::parse("file:///Probe.al").unwrap();
        ws.documents.open(uri.clone(), src.into()).unwrap();
        let visible = |range| {
            inlay_hints(&ws, &uri, range)
                .unwrap()
                .unwrap_or_default()
                .into_iter()
                .map(|hint| {
                    let AlInlayHintLabel::String(label) = hint.label;
                    (hint.position.line, hint.position.character, label)
                })
                .collect::<Vec<_>>()
        };
        let expected = [
            (4, 13, "Title:"),
            (4, 19, "Count:"),
            (6, 12, "CaptionText:"),
            (7, 12, "Enabled:"),
            (9, 13, "First:"),
            (10, 13, "First:"),
            (10, 16, "Second:"),
            (11, 13, "First:"),
            (11, 16, "Second:"),
            (11, 19, "Third:"),
        ]
        .map(|(line, col, label)| (line, col, label.to_owned()));
        assert_eq!(visible(full_range()), expected);
        for (line, character) in [(4, 19), (7, 12), (8, 15), (9, 18), (10, 18)] {
            let range = Range {
                start: Position { line, character },
                end: Position {
                    line,
                    character: character + 1,
                },
            };
            assert_eq!(
                visible(range),
                expected
                    .iter()
                    .filter(|h| (h.0, h.1) == (line, character))
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn missing_slots_still_exclude_shorter_overloads() {
        let src = r#"codeunit 50100 Probe
{
    procedure Caller()
    begin
        Pick(1, , 3);
        Pick(1, );
        Pick(1, 2, );
        Pick(1);
        Pick(1, 2, 3);
        Pick(1, /* , */ , 3);
    end;
    procedure Pick(Only: Integer) begin end;
    procedure Pick(First: Integer; Second: Integer; Third: Integer) begin end;
}"#;
        assert_eq!(
            parameter_labels(src),
            [
                "First:", "First:", "First:", "Second:", "Only:", "First:", "Second:", "Third:",
                "First:",
            ]
        );
    }

    #[test]
    fn complete_arguments_choose_overloads_by_arity_and_expression_type() {
        let src = r#"namespace Dispatch.Tasks;
        enum 50111 "Print Status" { value(1; Ready) {} }
        table 50112 "Posted Entry" { fields { field(1; "No."; Integer) { } } }
        table 50113 "Print Entry" { fields { field(1; "No."; Integer) { } } }
        codeunit 50110 "Test Call"
        {
            procedure Print()
            var
                Work: Record "Print Entry";
                Posted: Record "Posted Entry";
                Flag: Boolean;
            begin
                Route(-4);
                Route(-4.25);
                Route('🚚 Done');
                Route(true);
                Route(/* 📦 */ Flag);
                Route(Ready());
                Route(Work);
                Route(Posted);
                Route(Enum::"Print Status"::Ready);
                Route(2 + 8);
                Route(9, // comment
                    false);
                Remember(Flag);
                ConfirmNow(false, 'A;B');
            end;
            local procedure Route(WholeNumber: Integer) begin end;
            local procedure Route(Amount: Decimal) begin end;
            local procedure Route(Description: Text) begin end;
            local procedure Route(Visible: Boolean) begin end;
            local procedure Route(Job: Record "Print Entry") begin end;
            local procedure Route(History: Record "Posted Entry") begin end;
            local procedure Route(Stage: Enum "Print Status") begin end;
            local procedure Route(LeftValue: Integer; RightValue: Boolean) begin end;
            local procedure Ready(): Boolean begin exit(true); end;
            local procedure Remember(var "Reply: ""OK""": Boolean) begin end;
            local procedure ConfirmNow("Should; Save": Boolean; "Body, Text": Text) begin end;
        }"#;
        assert_eq!(
            parameter_labels(src),
            [
                "WholeNumber:",
                "Amount:",
                "Description:",
                "Visible:",
                "Visible:",
                "Visible:",
                "Job:",
                "History:",
                "Stage:",
                "WholeNumber:",
                "LeftValue:",
                "RightValue:",
                r#"Reply: "OK":"#,
                "Should; Save:",
                "Body, Text:"
            ]
        );
    }

    #[test]
    fn parsed_calls_preserve_the_receiver_and_quoted_spelling() {
        for (statement, before, name) in [
            ("DoThing(1)", "", "DoThing"),
            ("Rec.SetRange(1)", "Rec.", "SetRange"),
            ("Rec.Name.SetRange(1)", "Rec.Name.", "SetRange"),
            ("Device.GetPrinter().Put(1)", "Device.GetPrinter().", "Put"),
            (
                r#"Device."Print ""Item"""(1)"#,
                "Device.",
                r#""Print ""Item""""#,
            ),
            ("DoThing /* comment */ (1)", "", "DoThing"),
        ] {
            let text =
                format!("codeunit 50100 Test {{ procedure RunTest() begin {statement}; end; }}");
            let (_, tree) = parse(&text);
            let args = first_arg_list(tree.root_node()).unwrap();
            let call = call_site_from_arguments(args, &text).unwrap();
            assert_eq!(call.name, name);
            assert!(call.before_name.ends_with(before));
            assert_eq!(call.before_name.ends_with('.'), !before.is_empty());
        }
    }

    #[test]
    fn unresolved_and_empty_names_do_not_borrow_another_callers_parameters() {
        let src = r#"codeunit 50100 Test {
            procedure RunTest()
            begin
                Missing.DoThing(1);
                Missing.Message('x');
                Unknown(2);
                ""(3);
                DoThing(4);
            end;
            local procedure DoThing(Value: Integer) begin end;
        }"#;
        assert_eq!(parameter_labels(src), ["Value:"]);
    }

    #[test]
    fn viewport_clips_individual_arguments_and_return_types_in_utf16() {
        let src = "codeunit 50100 Test\r\n{\r\n    procedure RunTest()\r\n    begin\r\n        Pick(/* 📦 */ 1, // comment\r\n            2); Pick(3, /* 🧾 */ 4);\r\n    end;\r\n    procedure Pick(A: Integer; B: Integer): Integer\r\n    begin\r\n        exit(A + B);\r\n    end;\r\n}";
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/view-test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let config = al_project::config::InlayHintConfig {
            parameter_names: true,
            return_types: true,
        };
        let pos = |line, character| Position { line, character };
        let visible = |start, end| {
            inlay_hints_with_config(&ws, &uri, Range { start, end }, &config)
                .unwrap()
                .unwrap_or_default()
                .into_iter()
                .map(|h| {
                    let AlInlayHintLabel::String(label) = h.label;
                    (h.position, label)
                })
                .collect::<Vec<_>>()
        };
        let first = pos(4, 22);
        let second = pos(5, 12);
        let third = pos(5, 21);
        let fourth = pos(5, 33);
        let returns = pos(7, 42);
        assert_eq!(visible(first, second), [(first, "A:".into())]);
        assert_eq!(visible(second, third), [(second, "B:".into())]);
        assert_eq!(visible(third, fourth), [(third, "A:".into())]);
        assert_eq!(visible(fourth, returns), [(fourth, "B:".into())]);
        assert_eq!(visible(returns, pos(8, 0)), [(returns, ": Integer".into())]);
        assert!(visible(first, first).is_empty());
        assert!(visible(third, first).is_empty());
        assert!(visible(pos(4, 23), pos(5, 0)).is_empty());
    }

    #[test]
    fn parameter_hint_utf16_conversion() {
        // A non-ASCII identifier before the call site shifts the byte column
        // away from the UTF-16 column; the emitted hint position must use
        // UTF-16 code units, not raw bytes.
        let src = "codeunit 50100 Test\n{\n    procedure Caller()\n    var\n        Ünïcödé: Integer;\n    begin\n        Foo(Ünïcödé);\n    end;\n}";
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let arg_list = first_arg_list(tree.root_node()).expect("an argument list");
        let mut hints = Vec::new();
        add_parameter_hints(
            arg_list,
            &al_syntax::SourceLines::new(source),
            ["Value"],
            &full_range(),
            &mut hints,
        );
        assert_eq!(hints.len(), 1, "Expected one parameter hint: {hints:?}");
        let h = &hints[0];
        // The argument "Ünïcödé" starts at byte column 12 ("        Foo(" = 8
        // spaces + "Foo("). All ASCII before it, so UTF-16 == byte here, but
        // the conversion must not crash on the multibyte arg itself.
        assert_eq!(h.position.line, 6);
        assert_eq!(h.position.character, 12);
        let AlInlayHintLabel::String(s) = &h.label;
        assert_eq!(s, "Value:");
    }

    #[test]
    fn add_parameter_hints_stops_at_param_count() {
        // More arguments than known parameter names: only emit hints for the
        // params we know, never index out of bounds.
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        Foo(1, 2, 3);
    end;
}"#;
        let (text, tree) = parse(src);
        let source = text.as_bytes();
        let arg_list = first_arg_list(tree.root_node()).expect("an argument list");
        let mut hints = Vec::new();
        add_parameter_hints(
            arg_list,
            &al_syntax::SourceLines::new(source),
            ["Only"],
            &full_range(),
            &mut hints,
        );
        assert_eq!(
            hints.len(),
            1,
            "Should emit only one hint for one known param: {hints:?}"
        );
    }

    /// A hint far down the file must get the column of its own line, not of
    /// whichever line a rescan from byte 0 happened to land on.
    #[test]
    fn parameter_hints_use_the_right_line_far_into_the_file() {
        let mut src = String::from("codeunit 50100 Test\n{\n    procedure Caller()\n    begin\n");
        for _ in 0..500 {
            src.push_str("        Message('padding');\n");
        }
        src.push_str("        Foo('Ünïcödé', 2);\n    end;\n}\n");
        let (text, tree) = parse(&src);
        let source = text.as_bytes();
        let lines = al_syntax::SourceLines::new(source);
        let call_row = src.lines().position(|l| l.contains("Foo(")).unwrap();

        let arg_list = {
            let mut stack = vec![tree.root_node()];
            let mut found = None;
            while let Some(node) = stack.pop() {
                if node.kind() == "argument_list" && node.start_position().row == call_row {
                    found = Some(node);
                    break;
                }
                let mut cursor = node.walk();
                stack.extend(node.children(&mut cursor));
            }
            found.expect("the call's argument list")
        };

        let mut hints = Vec::new();
        add_parameter_hints(
            arg_list,
            &lines,
            ["First", "Second"],
            &full_range(),
            &mut hints,
        );
        assert_eq!(hints.len(), 2, "{hints:?}");
        assert_eq!(hints[0].position.line, call_row as u32);
        assert_eq!(hints[0].position.character, 12);
        // `'Ünïcödé'` is 9 UTF-16 units wide; the second argument starts after
        // it plus `, `.
        assert_eq!(hints[1].position.character, 23);
    }

    #[test]
    fn embedded_builtin_preserves_parameter_names_without_a_symbol_package() {
        let function = al_syntax::language_data::builtin_function_by_name("Message").unwrap();
        let src = "codeunit 50100 Test { procedure RunTest() begin Message('Hello'); end; }";
        assert_eq!(
            parameter_labels(src),
            [format!("{}:", function.parameters[0].name)]
        );
    }

    #[test]
    fn inlay_hints_none_for_unopened_document() {
        // No document in the store → get_or_parse returns None → no hints.
        let ws = Workspace::new();
        let uri = Url::parse("file:///nonexistent.al").unwrap();
        assert!(
            inlay_hints(&ws, &uri, full_range()).unwrap().is_none(),
            "an unopened document must produce no inlay hints"
        );
    }

    #[test]
    fn inlay_hints_emits_parameter_hints_for_open_document() {
        // Default config has parameter_names = true. Opening a file with a
        // local call should yield parameter hints end-to-end.
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        Add(1, 2);
    end;

    procedure Add(First: Integer; Second: Integer): Integer
    begin
    end;
}"#;
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/inlay_param_test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let hints = inlay_hints(&ws, &uri, full_range())
            .unwrap()
            .expect("some hints");
        let param_labels: Vec<String> = hints
            .iter()
            .filter(|h| h.kind == Some(AlInlayHintKind::Parameter))
            .map(|h| {
                let AlInlayHintLabel::String(s) = &h.label;
                s.clone()
            })
            .collect();
        assert_eq!(
            param_labels,
            vec!["First:".to_string(), "Second:".to_string()],
            "expected First:/Second: parameter hints end-to-end, got: {hints:?}"
        );
    }

    #[test]
    fn qualified_package_calls_show_parameter_names_from_the_chosen_namespace() {
        use al_symbols::{MethodSymbol, ObjectKind, ParameterSymbol, SymbolEntry};
        let ws = Workspace::new();
        let api = |id, namespace: &str, parameter: &str| SymbolEntry {
            kind: ObjectKind::Codeunit,
            id,
            namespace: namespace.into(),
            name: "Writer".into(),
            package: namespace.into(),
            methods: vec![MethodSymbol {
                name: "Print".into(),
                parameters: vec![ParameterSymbol {
                    name: parameter.into(),
                    type_name: "Integer".into(),
                    is_var: false,
                }],
                return_type: None,
                attributes: vec![],
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            ..Default::default()
        };
        ws.symbols
            .add_entries(&[api(50112, "Draft", "Pages"), api(50113, "Live", "Copies")]);
        let src = "codeunit 50100 UseWriter {
            procedure RunJob()
            var Device: Codeunit Live.Writer;
            begin Device.Print(2); end;
        }";
        let uri = Url::parse("file:///UseWriter.al").unwrap();
        ws.documents.open(uri.clone(), src.into()).unwrap();
        let hints = inlay_hints(&ws, &uri, full_range()).unwrap().unwrap();
        assert_eq!(hints.len(), 1, "{hints:?}");
        let AlInlayHintLabel::String(label) = &hints[0].label;
        assert_eq!(label, "Copies:");
    }

    #[test]
    fn inlay_hints_respects_disabled_parameter_names() {
        // With parameter_names disabled and return_types disabled (default),
        // a file that only has call sites yields no hints at all.
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        Add(1, 2);
    end;

    procedure Add(First: Integer; Second: Integer): Integer
    begin
    end;
}"#;
        let ws = Workspace::new();
        {
            let mut cfg = ws.config.try_write().unwrap();
            cfg.inlay_hints.parameter_names = false;
            cfg.inlay_hints.return_types = false;
        }
        let uri = Url::parse("file:///tmp/inlay_disabled_test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        assert!(
            inlay_hints(&ws, &uri, full_range()).unwrap().is_none(),
            "with both hint kinds disabled there should be no hints"
        );
    }

    #[test]
    fn inlay_hints_does_not_substitute_defaults_during_config_contention() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/inlay_config_contention.al").unwrap();
        ws.documents
            .open(
                uri.clone(),
                "codeunit 50100 Test { procedure Run() begin end; }".to_string(),
            )
            .unwrap();
        let _write_guard = ws.config.try_write().unwrap();
        let error = inlay_hints(&ws, &uri, full_range())
            .expect_err("held configuration write lock must be explicit");
        assert!(error.contains("configuration"));
    }

    #[test]
    fn inlay_hints_emits_return_type_hints_when_enabled() {
        // Enable return_types; a procedure with a return type must yield a
        // Type-kind hint via the top-level entry point.
        let src = r#"codeunit 50100 Test
{
    procedure GetCount(): Integer
    begin
    end;
}"#;
        let ws = Workspace::new();
        {
            let mut cfg = ws.config.try_write().unwrap();
            cfg.inlay_hints.parameter_names = false;
            cfg.inlay_hints.return_types = true;
        }
        let uri = Url::parse("file:///tmp/inlay_return_test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let hints = inlay_hints(&ws, &uri, full_range())
            .unwrap()
            .expect("a return-type hint");
        assert!(
            hints.iter().any(|h| h.kind == Some(AlInlayHintKind::Type)),
            "expected a Type-kind return hint, got: {hints:?}"
        );
    }
}
