//! With-statement elimination source action.

use crate::resolution::{self, ResolvedMemberKind};
use al_syntax::{binding, IdentifierText};
use std::collections::{hash_map::Entry, HashMap, HashSet};
use url::Url;

use super::{detect_indent, single_edit_ws};
use super::{CodeActionEntry, CodeActionKind, Range, TextEdit};
use al_workspace::Workspace;

/// Member resolution handles composed tables. Some symbol sources only
/// supply extension entries, with no base table to compose them against.
fn extension_fields(workspace: &Workspace, table: &str) -> HashSet<String> {
    let named = workspace.symbols.get_by_name(table);
    let extensions = workspace.symbols.get_extensions_of(table);
    let fallback = extensions.is_empty()
        && !named
            .iter()
            .any(|entry| entry.kind == al_symbols::ObjectKind::Table);
    extensions
        .iter()
        .chain(named.iter().filter(|_| fallback))
        .filter(|entry| entry.kind == al_symbols::ObjectKind::TableExtension)
        .flat_map(|entry| &entry.fields)
        .map(|field| field.name.identifier_key())
        .collect()
}

/// [`source_action_eliminate_with_in`] with the document's current text and tree, for tests.
#[cfg(test)]
pub(super) fn source_action_eliminate_with(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Option<CodeActionEntry> {
    let (_, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let cursor = super::ActionCursor::at(text, range.start)?;
    source_action_eliminate_with_in(workspace, uri, text, &tree, cursor.point)
}

/// Eliminate a `with` statement by qualifying field references with the record variable.
/// Detects `with X do begin...end` and replaces with the body, prefixing unqualified
/// identifiers with `X.` (AA0205 compliance).
pub(super) fn source_action_eliminate_with_in(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    point: tree_sitter::Point,
) -> Option<CodeActionEntry> {
    let root = tree.root_node();
    let source = text.as_bytes();
    let with_node = find_with_at_point(root, point)?;

    let value_node = with_node.child_by_field_name("value")?;
    let record_var = value_node.utf8_text(source).ok()?;
    let body = with_node.child_by_field_name("body")?;
    // Repeating an expression can repeat a call. Only duplicate a simple receiver.
    let mut simple_receiver = false;
    al_syntax::walk_tree(value_node, &mut |node| {
        simple_receiver |=
            binding::is_name_node(node) && node.byte_range() == value_node.byte_range();
    });
    if !simple_receiver
        || with_node.has_error()
        || al_syntax::has_ancestor_kind(with_node, "with_statement")
    {
        return None;
    }

    // Keep the original block, including its exact whitespace, when flattening
    // would discard comments or change the contents of a verbatim string.
    let mut preserve = false;
    if !al_syntax::walk_tree_until(with_node, &mut |node| {
        match node.kind() {
            "with_statement" if node != with_node => return false,
            "comment" if node.start_byte() < body.start_byte() => return false,
            "comment" | "verbatim_string" => preserve = true,
            _ => {}
        }
        true
    }) {
        return None;
    }

    let resolver = al_syntax::TypeResolver::new(tree, text);
    let at = al_syntax::ts_range_to_syntax(&value_node.range(), source).start;
    let receiver =
        resolution::members::resolve_receiver(workspace, uri, &resolver, record_var, at.into())
            .ok()?;
    let fields = receiver
        .as_ref()
        .and_then(|r| r.type_subtype.as_deref())
        .map(|table| extension_fields(workspace, table))
        .unwrap_or_default();
    let object = al_syntax::find_ancestor(with_node, |n| n.kind() == "object_declaration")?;
    let own = collect_own_procedure_names(object, source);
    let outer_record =
        binding::is_table(object) || !resolver.implicit_records(with_node).is_empty();
    let mut members: HashMap<String, Option<ResolvedMemberKind>> = HashMap::new();
    let builtins = crate::queries::signature::builtin_types(workspace).ok()?;
    let target_kind = resolution::target_for(workspace, uri);
    let target = if preserve {
        body
    } else {
        statement_list(body).unwrap_or(body)
    };
    let qualified = qualify_names(target, text, record_var, |node, name, call, assignment| {
        // Only a record method takes a field designator. A codeunit's
        // Validate(Name) reads Name as an ordinary value in the with scope.
        if let Some(argument) = binding::field_argument(node, source) {
            let callee = if let Some(expr) = argument.receiver_text(source) {
                resolution::members::resolve_receiver(workspace, uri, &resolver, expr, at.into())
                    .ok()??
            } else {
                receiver.clone()?
            };
            if callee.type_name.is_identifier("Record") {
                return Some(false);
            }
        }
        let key = name.identifier_key();
        if let Some(receiver) = &receiver {
            let kind = match members.entry(key.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let member = resolution::resolve_member(workspace, uri, receiver, name).ok()?;
                    entry.insert(member.map(|m| m.kind))
                }
            };
            match kind.as_ref() {
                Some(
                    ResolvedMemberKind::Procedure { .. } | ResolvedMemberKind::BuiltinMethod { .. },
                ) => {
                    // Overload selection between a table and page procedure
                    // requires more than matching the method name.
                    return (!own.contains(&key)).then_some(true);
                }
                Some(ResolvedMemberKind::Field { .. }) if !call => return Some(true),
                _ => {}
            }
        }
        if fields.contains(&key) && !call {
            return Some(true);
        }
        // Without symbols the structural fallback is safe only when no
        // enclosing record can supply the assignment target or method.
        let unresolved_assignment = assignment && resolver.resolve_type(name, at).is_none();
        let unresolved_call = call
            && !own.contains(&key)
            && !resolution::globals::functions(&builtins, target_kind)
                .any(|function| function.name().is_identifier(name));
        if unresolved_assignment || unresolved_call {
            return (!outer_record).then_some(true);
        }
        Some(false)
    })?;
    let qualified_body = if preserve {
        qualified
    } else {
        let block = target != body;
        let keep_block = block && fills_a_single_statement_slot(with_node);
        render_body(
            &qualified,
            &detect_indent(text, with_node.start_position().row as u32),
            keep_block,
            block && !keep_block && followed_by_semicolon(text, with_node),
        )
    };

    let start_row = with_node.start_position().row;
    let end_row = with_node.end_position().row;
    let start_line_text = text.lines().nth(start_row).unwrap_or("");
    let end_line_text = text.lines().nth(end_row).unwrap_or("");
    // The replaced span is the node's own, so the statement's `;` — which the
    // grammar keeps outside `with_statement` — and anything before `with` on
    // its line survive the edit.
    let edit = TextEdit {
        range: Range {
            start: super::Position {
                line: start_row as u32,
                character: al_syntax::byte_col_to_utf16_col(
                    start_line_text,
                    with_node.start_position().column,
                ),
            },
            end: super::Position {
                line: end_row as u32,
                character: al_syntax::byte_col_to_utf16_col(
                    end_line_text,
                    with_node.end_position().column,
                ),
            },
        },
        new_text: qualified_body,
    };

    Some(CodeActionEntry {
        title: format!("Eliminate with {} (AA0205)", record_var),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: false,
    })
}

/// Whether the `with` occupies a slot that accepts exactly one statement —
/// the consequence of an `if`, a loop body, and so on.
///
/// Inside a `statement_list` a `begin`/`end` body can be flattened: its
/// statements simply join the list. In a single-statement slot they cannot, or
/// only the first one stays under the `if`/loop, so the block has to stay.
fn fills_a_single_statement_slot(with_node: tree_sitter::Node) -> bool {
    let Some(statement) = with_node.parent() else {
        return false;
    };
    if statement.kind() != "statement" {
        return false;
    }
    statement
        .parent()
        .is_some_and(|parent| parent.kind() != "statement_list")
}

/// Whether the next non-whitespace byte after the `with` statement is its
/// terminating `;`.
///
/// A `begin`/`end` body already carries a `;` on its last statement, so when
/// the source supplies one too the emitted text must drop its own.
fn followed_by_semicolon(text: &str, with_node: tree_sitter::Node) -> bool {
    text.get(with_node.end_byte()..)
        .map(str::trim_start)
        .is_some_and(|rest| rest.starts_with(';'))
}

fn find_with_at_point(
    root: tree_sitter::Node,
    point: tree_sitter::Point,
) -> Option<tree_sitter::Node> {
    let mut node = root.descendant_for_point_range(point, point)?;
    while node.kind() != "with_statement" {
        node = node.parent()?;
    }
    Some(node)
}

fn statement_list(body: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let block = body.child(0).filter(|n| n.kind() == "begin_end_block")?;
    let mut cursor = block.walk();
    let list = block
        .children(&mut cursor)
        .find(|n| n.kind() == "statement_list");
    list
}

/// Only insert prefixes at bare AL names. Line-based substitution cannot
/// distinguish a continuation of a literal from code, or a member after a
/// line break from an unqualified name.
fn qualify_names(
    body: tree_sitter::Node,
    text: &str,
    record_var: &str,
    mut qualify: impl FnMut(tree_sitter::Node, &str, bool, bool) -> Option<bool>,
) -> Option<String> {
    let source = text.as_bytes();
    let mut output = String::new();
    let mut copied = body.start_byte();
    let complete = al_syntax::walk_tree_until(body, &mut |node| {
        if !binding::is_name_node(node) || !binding::is_bare_use(node, source) {
            return true;
        }
        let name = text[node.byte_range()].unquote_identifier();
        let assignment = text[node.end_byte()..body.end_byte()]
            .trim_start()
            .starts_with(":=");
        match qualify(node, &name, binding::is_call(node), assignment) {
            Some(true) => {
                output.push_str(&text[copied..node.start_byte()]);
                output.push_str(record_var);
                output.push('.');
                copied = node.start_byte();
            }
            Some(false) => {}
            None => return false,
        }
        true
    });
    output.push_str(&text[copied..body.end_byte()]);
    complete.then_some(output)
}

/// Render the replacement for the whole `with` statement: its body with every
/// field reference qualified by the record variable.
///
/// The result replaces the `with_statement` node's own span, so the first line
/// carries no indentation (it starts where `with` started) and there is no
/// trailing newline.
///
/// Each body line keeps its indentation *relative to the block*: the body is
/// copied out of the source, where every line but the first still carries its
/// original file indentation, so each continuation line is shifted by its
/// offset from the block's minimum. Emitting `indent + line.trim()` for every
/// line — as this used to — collapsed nested `begin`/`if` structure into one
/// column.
fn render_body(
    body: &str,
    indent: &str,
    keep_block: bool,
    drop_trailing_semicolon: bool,
) -> String {
    let lines: Vec<&str> = body.trim_end().lines().collect();
    let min_indent = lines
        .iter()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let body_indent = if keep_block {
        format!("{indent}    ")
    } else {
        indent.to_string()
    };

    let mut rendered: Vec<String> = Vec::with_capacity(lines.len() + 2);
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            rendered.push(String::new());
            continue;
        }
        let extra = if index == 0 {
            0
        } else {
            (line.len() - line.trim_start().len()).saturating_sub(min_indent)
        };
        // Line 0 starts at the `with` column, which the edit range already
        // covers, so it must not re-emit the statement's indentation.
        let prefix = if index == 0 && !keep_block {
            String::new()
        } else {
            format!("{body_indent}{}", " ".repeat(extra))
        };
        rendered.push(format!("{prefix}{trimmed}"));
    }

    if drop_trailing_semicolon {
        if let Some(last) = rendered.iter_mut().rev().find(|line| !line.is_empty()) {
            if last.ends_with(';') {
                last.pop();
            }
        }
    }

    if keep_block {
        rendered.insert(0, "begin".to_string());
        rendered.push(format!("{indent}end"));
    }

    rendered.join("\n")
}

/// Names of procedures/triggers declared by the object that contains the
/// `with` statement.
///
/// The fallback for unresolved calls used to turn
/// a call to the object's *own* helper — `with Cust do begin Helper(); end` —
/// into `Cust.Helper();`, code the compiler rejects. Collecting the object's
/// declarations lets those calls be left alone.
fn collect_own_procedure_names(root: tree_sitter::Node, source: &[u8]) -> HashSet<String> {
    let mut names = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration"
        ) {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(source).ok())
            {
                names.insert(name.unquote_identifier().identifier_key());
            }
            // Nested declarations do not exist in AL; skip the body.
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::code_actions::source_actions;
    use al_workspace::Workspace;
    use url::Url;

    fn open_doc(ws: &al_workspace::Workspace, uri: &url::Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    #[test]
    fn with_elimination_offered_on_with_statement() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do begin
            Name := 'Test';
            "No." := '10000';
        end;
    end;
}
"#;
        let uri = Url::parse("file:///test/With.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 8,
            },
            end: super::super::Position {
                line: 6,
                character: 8,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let with_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("with"))
            .collect();

        assert!(
            !with_actions.is_empty(),
            "Should offer 'Eliminate with' action"
        );

        let edit = with_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;
        assert!(
            new_text.contains("Cust.Name"),
            "Should qualify Name with Cust"
        );
        assert!(
            new_text.contains("Cust.\"No.\""),
            "Should qualify \"No.\" with Cust"
        );
        assert!(
            !new_text.contains("with Cust do"),
            "Should remove with wrapper"
        );
    }

    // Parse the line fixtures in statement context so they exercise the
    // same bare-name and call detection as a complete with statement.
    fn qualify_fragment(line: &str, record: &str, fields: &[String], structural: bool) -> String {
        let prefix = "codeunit 50100 Example { procedure RunTest() begin ";
        let suffix = "\nend; }";
        let text = format!("{prefix}{line}{suffix}");
        let parsed = al_syntax::AlParser::parse_quick(&text);
        let result = qualify_names(
            parsed.tree.root_node(),
            &text,
            record,
            |_, name, call, assignment| {
                Some(
                    (structural && (assignment || call))
                        || fields.iter().any(|f| f.is_identifier(name)),
                )
            },
        )
        .unwrap();
        result
            .strip_prefix(prefix)
            .unwrap()
            .strip_suffix(suffix)
            .unwrap()
            .to_string()
    }

    fn qualify_line(line: &str, record: &str, fields: &[String]) -> String {
        qualify_fragment(line, record, fields, true)
    }

    fn substitute_field_names(line: &str, record: &str, fields: &[String]) -> String {
        qualify_fragment(line, record, fields, false)
    }

    #[test]
    fn qualify_line_does_not_skip_keyword_prefixed_identifiers() {
        // Field names that start with AL keywords must still be qualified.
        // e.g. EndDate, FormatText, CaseNo must not be silently dropped by
        // the whole-word keyword guard.
        assert!(
            qualify_line("EndDate := Today;", "Rec", &[]).starts_with("Rec."),
            "EndDate starts with 'end' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("FormatText := 'X';", "Rec", &[]).starts_with("Rec."),
            "FormatText starts with 'for' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("CaseNo := 1;", "Rec", &[]).starts_with("Rec."),
            "CaseNo starts with 'case' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("IfFlag := true;", "Rec", &[]).starts_with("Rec."),
            "IfFlag starts with 'if' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("MessageText := '';", "Rec", &[]).starts_with("Rec."),
            "MessageText starts with 'message' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("ExitCode := 0;", "Rec", &[]).starts_with("Rec."),
            "ExitCode starts with 'exit' but is not a keyword — must be qualified"
        );
        assert!(
            qualify_line("ErrorText := '';", "Rec", &[]).starts_with("Rec."),
            "ErrorText starts with 'error' but is not a keyword — must be qualified"
        );
    }

    #[test]
    fn qualify_line_skips_al_keywords_exactly() {
        assert_eq!(qualify_line("end;", "Rec", &[]), "end;");
        assert_eq!(qualify_line("begin", "Rec", &[]), "begin");
        assert_eq!(qualify_line("end", "Rec", &[]), "end");
        assert!(qualify_line("if x = 1 then", "Rec", &[]).starts_with("if"));
        assert!(qualify_line("for i := 1 to 10 do", "Rec", &[]).starts_with("for"));
        assert!(qualify_line("while x > 0 do", "Rec", &[]).starts_with("while"));
        assert!(qualify_line("case x of", "Rec", &[]).starts_with("case"));
    }

    #[test]
    fn qualify_line_skips_already_qualified_references() {
        // Rec.Field := X should not become Rec2.Rec.Field := X
        assert_eq!(
            qualify_line("Rec.Name := 'X';", "Rec2", &[]),
            "Rec.Name := 'X';"
        );
        assert_eq!(
            qualify_line("Customer.\"No.\" := '100';", "Rec", &[]),
            "Customer.\"No.\" := '100';"
        );
    }

    #[test]
    fn with_elimination_not_offered_outside_with() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    begin
        Message('Hello');
    end;
}
"#;
        let uri = Url::parse("file:///test/NoWith.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 4,
                character: 8,
            },
            end: super::super::Position {
                line: 4,
                character: 8,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let with_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("with"))
            .collect();

        assert!(with_actions.is_empty(), "Should NOT offer on non-with code");
    }

    // Composition keeps only the first field at each ID, including in fixtures.
    fn field(id: i32, name: &str) -> al_symbols::FieldSymbol {
        al_symbols::FieldSymbol {
            id,
            name: name.to_string(),
            type_name: "Text".to_string(),
            properties: Vec::new(),
        }
    }

    fn table_entry(
        kind: al_symbols::ObjectKind,
        name: &str,
        extends: Option<&str>,
        fields: Vec<al_symbols::FieldSymbol>,
    ) -> al_symbols::SymbolEntry {
        al_symbols::SymbolEntry {
            synthetic: false,
            kind,
            id: 50100,
            name: name.to_string(),
            extends: extends.map(str::to_string),
            extends_app_id: None,
            implements: Vec::new(),
            package: "Test".to_string(),
            namespace: String::new(),
            methods: Vec::new(),
            fields,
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

    /// Field words appear all the time inside AL captions and messages;
    /// rewriting them corrupts user-visible text.
    #[test]
    fn substitute_field_names_leaves_string_literals_and_comments_alone() {
        let fields = vec!["Name".to_string()];
        assert_eq!(
            substitute_field_names("Message('Name: %1', Name);", "Cust", &fields),
            "Message('Name: %1', Cust.Name);"
        );
        assert_eq!(
            substitute_field_names("x := 1; // set the Name here", "Cust", &fields),
            "x := 1; // set the Name here"
        );
        assert_eq!(
            substitute_field_names("Message('it''s a Name', Name);", "Cust", &fields),
            "Message('it''s a Name', Cust.Name);"
        );
    }

    #[test]
    fn substitute_field_names_qualifies_quoted_identifiers_once() {
        let fields = vec!["No.".to_string()];
        assert_eq!(
            substitute_field_names("\"No.\" := '10000';", "Cust", &fields),
            "Cust.\"No.\" := '10000';"
        );
        // Already qualified — must not be re-qualified.
        assert_eq!(
            substitute_field_names("Cust.\"No.\" := '10000';", "Cust", &fields),
            "Cust.\"No.\" := '10000';"
        );
    }

    /// The structural pass qualified any line starting with `Ident(`, so a call
    /// to the object's own helper became `Cust.Helper();`, which does not compile.
    #[test]
    fn with_elimination_does_not_qualify_own_procedure_calls() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do begin
            Helper();
            Message('done');
        end;
    end;

    local procedure Helper()
    begin
    end;
}
"#;
        let uri = Url::parse("file:///test/WithOwnProc.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 8,
            },
            end: super::super::Position {
                line: 6,
                character: 8,
            },
        };
        let action = source_action_eliminate_with(&ws, &uri, al_code, range)
            .expect("eliminate-with action should be offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "with_elimination own procedure",
        );
        assert!(
            !updated.contains("Cust.Helper"),
            "own-procedure call must not be qualified: {updated}"
        );
        assert!(updated.contains("Helper();"), "{updated}");
    }

    /// Fields contributed by a tableextension are just as unqualified as the
    /// base table's once the `with` is gone.
    #[test]
    fn with_elimination_qualifies_table_extension_fields() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(
                al_symbols::ObjectKind::Table,
                "Customer",
                None,
                vec![field(2, "Name")],
            ),
            table_entry(
                al_symbols::ObjectKind::TableExtension,
                "Customer Ext",
                Some("Customer"),
                vec![field(50100, "Loyalty Points")],
            ),
        ]);

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do begin
            Name := 'X';
            "Loyalty Points" := 1;
        end;
    end;
}
"#;
        let uri = Url::parse("file:///test/WithExtFields.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 8,
            },
            end: super::super::Position {
                line: 6,
                character: 8,
            },
        };
        let action = source_action_eliminate_with(&ws, &uri, al_code, range)
            .expect("eliminate-with action should be offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "with_elimination tableextension fields",
        );
        assert!(updated.contains("Cust.Name"), "{updated}");
        assert!(
            updated.contains("Cust.\"Loyalty Points\""),
            "tableextension field must be qualified: {updated}"
        );
    }

    fn customer_workspace() -> Workspace {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            al_symbols::ObjectKind::Table,
            "Customer",
            None,
            vec![field(2, "Name"), field(1, "No."), field(3, "Blocked")],
        )]);
        ws
    }

    fn eliminate_with_at(
        ws: &Workspace,
        name: &str,
        al_code: &str,
        line: u32,
        character: u32,
    ) -> String {
        let uri = Url::parse(&format!("file:///test/{name}.al")).unwrap();
        open_doc(ws, &uri, al_code);
        let range = Range {
            start: super::super::Position { line, character },
            end: super::super::Position { line, character },
        };
        let action = source_action_eliminate_with(ws, &uri, al_code, range)
            .expect("eliminate-with action should be offered");
        super::super::test_support::assert_action_applies_cleanly(al_code, &action, name)
    }

    #[test]
    fn with_elimination_checks_the_receiver_of_validate() {
        let code = r#"codeunit 50100 Example
{
    procedure RunTest(Cust: Record Customer; Other: Record Customer; Helper: Codeunit Validator)
    begin
        with Cust do begin
            Helper.Validate(Name);
            Other.Validate(Name, Name);
            Validate(Name, Name);
        end;
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "Validate", code, 4, 8);
        assert!(updated.contains("Helper.Validate(Cust.Name);"), "{updated}");
        assert!(
            updated.contains("Other.Validate(Name, Cust.Name);"),
            "{updated}"
        );
        assert!(
            updated.contains("Cust.Validate(Name, Cust.Name);"),
            "{updated}"
        );
    }

    #[test]
    fn with_elimination_declines_unresolved_assignments_in_implicit_scope() {
        let ws = customer_workspace();
        ws.symbols.add_entries(&[table_entry(
            al_symbols::ObjectKind::Table,
            "Vendor",
            None,
            vec![field(1, "OuterOnly")],
        )]);
        let code = r#"page 50100 Example
{
    SourceTable = Vendor;
    procedure RunTest(Cust: Record Customer)
    begin
        with Cust do OuterOnly := 'X';
        with Cust do UnknownField := 'X';
        with Cust do Name := 'X';
    end;
}
"#;
        let updated = eliminate_with_at(&ws, "Outer", code, 7, 8);
        assert_eq!(updated, code.replace("with Cust do Name", "Cust.Name"));
        let uri = Url::parse("file:///test/Outer.al").unwrap();
        for line in [5, 6] {
            let point = super::super::Position { line, character: 8 };
            let range = Range {
                start: point,
                end: point,
            };
            assert!(
                source_action_eliminate_with(&ws, &uri, code, range).is_none(),
                "line {line}"
            );
        }
    }

    #[test]
    fn with_elimination_qualifies_only_known_inner_methods_in_implicit_scope() {
        let ws = Workspace::new();
        let table = |id, name: &str, method: &str| {
            let mut entry = table_entry(al_symbols::ObjectKind::Table, name, None, vec![]);
            entry.id = id;
            entry.methods.push(al_symbols::MethodSymbol {
                name: method.into(),
                parameters: vec![],
                return_type: None,
                attributes: vec![],
                is_local: false,
                is_internal: false,
                is_protected: false,
            });
            entry
        };
        ws.symbols.add_entries(&[
            table(50101, "Customer", "InnerOnly"),
            table(50102, "Vendor", "OuterOnly"),
        ]);
        let code = r#"page 50100 Example
{
    SourceTable = Vendor;
    procedure RunTest(Cust: Record Customer)
    begin
        with Cust do OuterOnly();
        with Cust do InnerOnly();
    end;
}
"#;
        let updated = eliminate_with_at(&ws, "OuterMethod", code, 6, 8);
        assert_eq!(
            updated,
            code.replace("with Cust do InnerOnly()", "Cust.InnerOnly()")
        );
        let uri = Url::parse("file:///test/OuterMethod.al").unwrap();
        let point = super::super::Position {
            line: 5,
            character: 8,
        };
        let range = Range {
            start: point,
            end: point,
        };
        assert!(source_action_eliminate_with(&ws, &uri, code, range).is_none());
    }

    #[test]
    fn with_elimination_preserves_trivia_and_qualified_members() {
        let code = r#"codeunit 50100 Example
{
    procedure RunTest(Cust: Record Customer; Other: Record Customer)
    begin
        Message('🐈'); with Cust do begin
            /* Name
            Name := 'unchanged';
            */
            Name := Other. Name;
            Other.
                "No." := "No.";
            Message(@'Name
  Name := 🐈', Name); // Name
        end;
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "Trivia", code, 4, 23);
        assert_eq!(
            updated,
            code.replace("with Cust do ", "")
                .replace("Name := Other.", "Cust.Name := Other.")
                .replace(":= \"No.\";", ":= Cust.\"No.\";")
                .replace("🐈', Name)", "🐈', Cust.Name)")
        );
    }

    #[test]
    fn with_elimination_uses_the_enclosing_procedure_in_an_if_arm() {
        let code = r#"codeunit 50100 Example
{
    procedure RunTest(Cust: Record Customer; Ok: Boolean)
    begin
        if Ok then with Cust do Message('é', Name) else Message('no');
    end;

    procedure Another(Cust: Record Vendor; Name: Text)
    begin
        Message('é', Name);
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "Scope", code, 4, 19);
        assert_eq!(
            updated,
            code.replace("with Cust do Message('é', Name)", "Message('é', Cust.Name)")
        );
    }

    #[test]
    fn with_elimination_declines_nested_receivers_and_ambiguous_calls() {
        let ws = Workspace::new();
        let mut table = table_entry(
            al_symbols::ObjectKind::Table,
            "Customer",
            None,
            vec![field(2, "Name")],
        );
        table.methods.push(al_symbols::MethodSymbol {
            name: "Stamp".into(),
            parameters: vec![],
            return_type: None,
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        });
        ws.symbols.add_entries(&[table]);
        for (i, statement) in [
            "with Cust do with Other do Name := 'X';",
            "with Cust do Stamp();",
            "with Cust /* keep me */ do Name := 'X';",
        ]
        .iter()
        .enumerate()
        {
            let code = format!("page 50100 Example\n{{\n    procedure RunTest(Cust: Record Customer; Other: Record Customer)\n    begin\n        {statement}\n    end;\n    procedure Stamp() begin end;\n}}");
            let parsed = al_syntax::AlParser::parse_quick(&code);
            assert!(!parsed.tree.root_node().has_error(), "{statement}");
            let uri = Url::parse(&format!("file:///test/Unsafe{i}.al")).unwrap();
            open_doc(&ws, &uri, &code);
            let point = super::super::Position {
                line: 4,
                character: 8,
            };
            assert!(
                source_action_eliminate_with(
                    &ws,
                    &uri,
                    &code,
                    Range {
                        start: point,
                        end: point
                    }
                )
                .is_none(),
                "{statement}"
            );
        }
    }

    /// The grammar keeps a statement's `;` outside the `with_statement` node,
    /// so a whole-line replacement range deletes it.
    #[test]
    fn with_elimination_keeps_the_terminating_semicolon_of_a_single_statement_body() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do Name := 'X';
        Message('done');
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "WithSingle", al_code, 6, 8);
        assert_eq!(
            updated,
            r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        Cust.Name := 'X';
        Message('done');
    end;
}
"#
        );
    }

    /// The edit must start at the node's own column, not at column 0, or every
    /// `with` that shares a line with other code loses that code.
    #[test]
    fn with_elimination_keeps_code_before_the_with_on_the_same_line() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(Found: Boolean)
    var
        Cust: Record Customer;
    begin
        if Found then with Cust do Name := 'X';
        Message('done');
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "WithPrefix", al_code, 6, 22);
        assert_eq!(
            updated,
            r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(Found: Boolean)
    var
        Cust: Record Customer;
    begin
        if Found then Cust.Name := 'X';
        Message('done');
    end;
}
"#
        );
    }

    /// A `begin`/`end` body used as a control statement's single-statement slot
    /// has to keep its block, otherwise only the first statement stays
    /// conditional.
    #[test]
    fn with_elimination_keeps_the_block_when_the_with_is_an_if_consequence() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(Found: Boolean)
    var
        Cust: Record Customer;
    begin
        if Found then with Cust do begin
            Name := 'X';
            Blocked := 1;
        end;
        Message('done');
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "WithIfBlock", al_code, 6, 22);
        assert_eq!(
            updated,
            r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(Found: Boolean)
    var
        Cust: Record Customer;
    begin
        if Found then begin
            Cust.Name := 'X';
            Cust.Blocked := 1;
        end;
        Message('done');
    end;
}
"#
        );
    }

    /// Emitting every body line at the `with` statement's own indent flattens
    /// nested `begin`/`if` structure into one column.
    #[test]
    fn with_elimination_preserves_relative_indentation_of_a_nested_body() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do begin
            if Blocked = 0 then begin
                Name := 'X';
                Modify();
            end;
        end;
        Message('done');
    end;
}
"#;
        let updated = eliminate_with_at(&customer_workspace(), "WithNested", al_code, 6, 8);
        assert_eq!(
            updated,
            r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        if Cust.Blocked = 0 then begin
            Cust.Name := 'X';
            Cust.Modify();
        end;
        Message('done');
    end;
}
"#
        );
    }

    #[test]
    fn with_elimination_edit_reparses_cleanly() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            al_symbols::ObjectKind::Table,
            "Customer",
            None,
            vec![field(2, "Name"), field(1, "No.")],
        )]);

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff()
    var
        Cust: Record Customer;
    begin
        with Cust do begin
            Name := 'Test';
            "No." := '10000';
            Message('Name is %1', Name);
        end;
    end;
}
"#;
        let uri = Url::parse("file:///test/WithApply.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 8,
            },
            end: super::super::Position {
                line: 6,
                character: 8,
            },
        };
        let action = source_action_eliminate_with(&ws, &uri, al_code, range)
            .expect("eliminate-with action should be offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "with_elimination",
        );
        assert!(updated.contains("Cust.Name := 'Test';"), "{updated}");
        assert!(updated.contains("Cust.\"No.\" := '10000';"), "{updated}");
        assert!(
            updated.contains("Message('Name is %1', Cust.Name);"),
            "literal must be untouched: {updated}"
        );
    }
}
