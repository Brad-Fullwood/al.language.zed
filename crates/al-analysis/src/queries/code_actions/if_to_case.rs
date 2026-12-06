//! If-to-case conversion source action.

use url::Url;

use super::{detect_indent, single_edit_ws};
use super::{CodeActionEntry, CodeActionKind, Range, TextEdit};

/// [`source_action_if_to_case_in`] with the document's current text and tree, for tests.
#[cfg(test)]
pub(super) fn source_action_if_to_case(
    workspace: &al_workspace::Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Option<CodeActionEntry> {
    match al_source::parsing::get_or_parse(&workspace.documents, uri) {
        Some((_, tree)) => source_action_if_to_case_in(uri, text, &tree, range),
        None => None,
    }
}

pub(super) fn source_action_if_to_case_in(
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    range: Range,
) -> Option<CodeActionEntry> {
    let root = tree.root_node();
    let source = text.as_bytes();

    // Find the if_statement node at the cursor position.
    // LSP positions use UTF-16 code units for character offset; tree-sitter uses byte offsets.
    // Bounds-check the line index: a stale range from the client (sent before
    // the document was edited) could point past the end of the document. Without
    // the check, lines().nth() returns None and unwrap_or("") silently makes
    // col_bytes = 0, yielding a Point at (start_line, 0) that does not
    // correspond to the user's cursor — the action would either misfire or
    // attach to the wrong if_statement at the document start.
    let cursor_line = text.lines().nth(range.start.line as usize)?;
    let col_bytes =
        crate::resolution::utf16_col_to_byte_offset(cursor_line, range.start.character as usize);
    let point = tree_sitter::Point::new(range.start.line as usize, col_bytes);
    let if_node = find_outermost_if_at_point(root, point)?;

    let mut branches: Vec<(String, String, String)> = Vec::new();
    let mut else_body: Option<String> = None;
    let mut common_var: Option<String> = None;

    walk_if_chain(
        if_node,
        source,
        &mut branches,
        &mut else_body,
        &mut common_var,
    );

    if branches.len() < 3 || common_var.is_none() {
        return None;
    }

    let var_name = common_var?;
    let indent = detect_indent(text, if_node.start_position().row as u32);
    let inner_indent = format!("{}    ", indent);
    let body_indent = format!("{}        ", indent);

    // The first line replaces the `if` in place, so it must not re-emit the
    // statement's own indentation.
    let mut case_text = format!("case {} of\n", var_name);
    for (_, value, body) in &branches {
        case_text.push_str(&format!("{}{}:\n", inner_indent, value));
        push_branch_body(&mut case_text, body, &body_indent);
    }
    if let Some(ref eb) = else_body {
        case_text.push_str(&format!("{}else\n", inner_indent));
        push_branch_body(&mut case_text, eb, &body_indent);
    }
    // No trailing newline: the replaced range stops at the end of the
    // `if_statement` node, so the statement's own `;` (which the grammar puts
    // *outside* the node) and anything else on that line stay intact.
    case_text.push_str(&format!("{}end", indent));

    let start_row = if_node.start_position().row;
    let end_row = if_node.end_position().row;
    let start_line_text = text.lines().nth(start_row).unwrap_or("");
    let end_line_text = text.lines().nth(end_row).unwrap_or("");
    let edit = TextEdit {
        range: Range {
            start: super::Position {
                line: start_row as u32,
                character: al_syntax::byte_col_to_utf16_col(
                    start_line_text,
                    if_node.start_position().column,
                ),
            },
            end: super::Position {
                line: end_row as u32,
                character: al_syntax::byte_col_to_utf16_col(
                    end_line_text,
                    if_node.end_position().column,
                ),
            },
        },
        new_text: case_text,
    };

    Some(CodeActionEntry {
        title: format!("Convert to case statement on '{}'", var_name),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: false,
    })
}

/// Append one case-branch body to `out`, re-indented under `body_indent` and
/// terminated with `;`.
///
/// The branch body is copied out of the source verbatim, so every line after
/// the first still carries its original file indentation while the first line
/// (which started at the node position) carries none. Emitting
/// `body_indent + line.trim()` for every line — as this used to — flattened all
/// nested `begin/end` and `if` structure inside the branch. Relative
/// indentation is therefore preserved by shifting each continuation line by its
/// offset from the block's own minimum indentation.
///
/// AL separates case branches with `;`, and the grammar puts a statement's
/// terminating `;` *outside* the `if_statement` node, so the extracted body
/// never carries one. Append it when it is missing, otherwise the generated
/// `case` does not compile.
fn push_branch_body(out: &mut String, body: &str, body_indent: &str) {
    let lines: Vec<&str> = body.trim_end().lines().collect();
    if lines.is_empty() {
        return;
    }
    let min_indent = lines
        .iter()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);

    let mut rendered: Vec<String> = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            rendered.push(String::new());
            continue;
        }
        let extra = if index == 0 {
            0
        } else {
            (line.len() - line.trim_start().len()).saturating_sub(min_indent)
        };
        rendered.push(format!("{body_indent}{}{}", " ".repeat(extra), line.trim()));
    }

    if let Some(last) = rendered.iter_mut().rev().find(|line| !line.is_empty()) {
        if !last.trim_end().ends_with(';') {
            last.push(';');
        }
    }

    for line in rendered {
        out.push_str(&line);
        out.push('\n');
    }
}

fn find_outermost_if_at_point(
    root: tree_sitter::Node,
    point: tree_sitter::Point,
) -> Option<tree_sitter::Node> {
    let mut node = root.descendant_for_point_range(point, point)?;

    while node.kind() != "if_statement" {
        node = node.parent()?;
    }

    // Walk up further to find the outermost if in the chain.
    // The chain structure is: if_statement -> statement(alternative) -> if_statement
    // So the parent of an inner if_statement is a `statement` node, whose parent is the outer if_statement.
    loop {
        let stmt_parent = node.parent();
        if let Some(stmt) = stmt_parent {
            if let Some(if_parent) = stmt.parent() {
                if if_parent.kind() == "if_statement" {
                    if let Some(alt) = if_parent.child_by_field_name("alternative") {
                        if alt.id() == stmt.id() {
                            node = if_parent;
                            continue;
                        }
                    }
                }
            }
        }
        break;
    }

    Some(node)
}

/// Each branch is (variable_text, value_text, body_text).  Sets
/// `common_var` to `None` if variables differ across branches.  An iterative
/// loop avoids unbounded recursion on deeply nested if/else chains.
fn walk_if_chain(
    node: tree_sitter::Node,
    source: &[u8],
    branches: &mut Vec<(String, String, String)>,
    else_body: &mut Option<String>,
    common_var: &mut Option<String>,
) {
    let mut current = node;
    loop {
        if current.kind() != "if_statement" {
            return;
        }

        if let Some(condition) = current.child_by_field_name("condition") {
            if let Some((var, val)) = extract_equality_operands(condition, source) {
                match common_var {
                    Some(ref cv) if !cv.eq_ignore_ascii_case(&var) => {
                        *common_var = None;
                        return;
                    }
                    None if branches.is_empty() => {
                        *common_var = Some(var.clone());
                    }
                    _ => {}
                }

                let body = current
                    .child_by_field_name("consequence")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("")
                    .to_string();
                branches.push((var, val, body));
            } else {
                *common_var = None;
                return;
            }
        }

        let Some(alt) = current.child_by_field_name("alternative") else {
            return;
        };
        // The alternative is a `statement` node wrapping the actual node.
        let inner = if alt.kind() == "statement" && alt.child_count() == 1 {
            alt.child(0).unwrap_or(alt)
        } else {
            alt
        };
        if inner.kind() == "if_statement" {
            current = inner;
        } else {
            *else_body = alt.utf8_text(source).ok().map(|s| s.to_string());
            return;
        }
    }
}

/// Extract (left, right) from an equality expression `left = right`.
/// Tree-sitter structure: expression -> unary_expression, binary_operator(operator "="), unary_expression
fn extract_equality_operands(node: tree_sitter::Node, source: &[u8]) -> Option<(String, String)> {
    // Iteratively unwrap single-child wrapper nodes to avoid recursion on
    // deeply nested AST wrappers.
    let mut node = node;
    while node.child_count() == 1 {
        node = node.child(0)?;
    }

    let child_count = node.child_count();
    if child_count < 3 {
        return None;
    }

    // Find the `=` operator — can be `binary_operator` wrapping `operator`, or direct `operator`
    let mut eq_idx = None;
    for i in 0..child_count {
        let child = node.child(i)?;
        let is_eq = match child.kind() {
            "binary_operator" | "operator" => child
                .utf8_text(source)
                .ok()
                .map(|t| t.trim() == "=")
                .unwrap_or(false),
            _ => false,
        };
        if is_eq {
            eq_idx = Some(i);
            break;
        }
    }

    let eq_idx = eq_idx?;
    if eq_idx == 0 || eq_idx + 1 >= child_count {
        return None;
    }

    let left_start = node.child(0)?.start_byte();
    let left_end = node.child(eq_idx)?.start_byte();
    let left = std::str::from_utf8(&source[left_start..left_end])
        .ok()?
        .trim()
        .to_string();

    let right_start = node.child(eq_idx)?.end_byte();
    let right_end = node.child(child_count - 1)?.end_byte();
    let right = std::str::from_utf8(&source[right_start..right_end])
        .ok()?
        .trim()
        .to_string();

    if left.is_empty() || right.is_empty() {
        return None;
    }

    // Normalize Yoda-style conditions: if the left side is a literal (number, quoted
    // string, keyword), swap so the variable is always the first element.
    if is_literal(&left) && !is_literal(&right) {
        Some((right, left))
    } else {
        Some((left, right))
    }
}

/// Handles: integer/decimal numbers, single-quoted AL strings, `true`/`false`.
fn is_literal(s: &str) -> bool {
    let t = s.trim();
    if t.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '-')
        && t.chars().skip(1).all(|c| c.is_ascii_digit() || c == '.')
    {
        return true;
    }
    if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        return true;
    }
    if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        return true;
    }
    false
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
    fn if_to_case_offered_for_3_branch_chain() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two')
        else if x = 3 then
            Message('three');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfCase.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(
            !case_actions.is_empty(),
            "Should offer 'Convert to case' action"
        );

        let edit = case_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;
        assert!(new_text.contains("case x of"), "Should have 'case x of'");
        assert!(new_text.contains("1:"), "Should have branch for value 1");
        assert!(new_text.contains("2:"), "Should have branch for value 2");
        assert!(new_text.contains("3:"), "Should have branch for value 3");
        assert!(new_text.contains("end"), "Should close with 'end'");
    }

    #[test]
    fn if_to_case_not_offered_for_2_branches() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfCase.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(
            case_actions.is_empty(),
            "Should NOT offer conversion for only 2 branches"
        );
    }

    #[test]
    fn if_to_case_not_offered_for_different_variables() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer; y: Integer)
    begin
        if x = 1 then
            Message('one')
        else if y = 2 then
            Message('two')
        else if x = 3 then
            Message('three');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfCase.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(
            case_actions.is_empty(),
            "Should NOT offer when branches compare different variables"
        );
    }

    #[test]
    fn if_to_case_preserves_else_clause() {
        let ws = Workspace::new();

        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two')
        else if x = 3 then
            Message('three')
        else
            Message('default');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfCase.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(
            !case_actions.is_empty(),
            "Should offer conversion with else"
        );

        let edit = case_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;
        assert!(new_text.contains("else"), "Should preserve else clause");
    }

    // Bug: if_to_case indentation loss
    // The generated case statement should preserve the body indentation
    // relative to the case label, not strip all indentation.
    #[test]
    fn if_to_case_preserves_relative_indentation_in_begin_end_body() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then begin
            Message('one');
            x := 10;
        end else if x = 2 then begin
            Message('two');
            x := 20;
        end else if x = 3 then begin
            Message('three');
            x := 30;
        end;
    end;
}
"#;
        let uri = Url::parse("file:///test/IfIndent.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(!case_actions.is_empty(), "Should offer conversion");
        let edit = case_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;
        assert!(new_text.contains("begin"), "Body should contain begin");
        assert!(new_text.contains("end"), "Body should contain end");
        let msg_line = new_text
            .lines()
            .find(|l| l.contains("Message('one')"))
            .expect("should have Message line");
        let label_line = new_text
            .lines()
            .find(|l| l.trim() == "1:")
            .expect("should have 1: label");
        assert!(
            msg_line.len() - msg_line.trim_start().len()
                > label_line.len() - label_line.trim_start().len(),
            "Body should be indented more than label"
        );
    }

    // Bug: if_to_case Yoda-style conditions
    // `if 'X' = Var then` should be treated as `Var = 'X'` for the case variable
    #[test]
    fn if_to_case_handles_yoda_style_conditions() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if 1 = x then
            Message('one')
        else if 2 = x then
            Message('two')
        else if 3 = x then
            Message('three');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfYoda.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();

        assert!(
            !case_actions.is_empty(),
            "Should offer conversion for yoda-style"
        );
        let edit = case_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let new_text = &edits[0].new_text;
        assert!(
            new_text.contains("case x of"),
            "Should use variable x in case, not literal"
        );
    }

    #[test]
    fn if_to_case_offered_when_line_has_multibyte_prefix() {
        let ws = Workspace::new();
        // Procedure name contains a non-ASCII character so line offsets differ
        let al_code = "codeunit 50100 \"My Codeunit\"\n{\n    procedure Ångström(x: Integer)\n    begin\n        if x = 1 then\n            Message('one')\n        else if x = 2 then\n            Message('two')\n        else if x = 3 then\n            Message('three');\n    end;\n}\n";
        let uri = Url::parse("file:///test/IfUtf16.al").unwrap();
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
        let case_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Convert to case"))
            .collect();
        assert!(
            !case_actions.is_empty(),
            "Should offer if-to-case conversion"
        );
    }

    #[test]
    fn source_action_if_to_case_returns_none_for_out_of_range_line() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "Test"
{
    procedure DoIt(x: Integer)
    begin
        if x = 1 then
            Message('one');
    end;
}
"#;
        let uri = Url::parse("file:///test/IfRange.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let total_lines = al_code.lines().count() as u32;
        let range = Range {
            start: super::super::Position {
                line: total_lines + 5,
                character: 0,
            },
            end: super::super::Position {
                line: total_lines + 5,
                character: 0,
            },
        };

        // Call the if_to_case helper directly so we don't depend on the rest of
        // source_actions() which may panic on truly extreme stale ranges.
        let action = source_action_if_to_case(&ws, &uri, al_code, range);
        assert!(
            action.is_none(),
            "Out-of-range line must not yield an if-to-case action; got: {:?}",
            action
        );
    }

    fn convert(al_code: &str, uri_str: &str, cursor_line: u32) -> (String, String) {
        let ws = Workspace::new();
        let uri = Url::parse(uri_str).unwrap();
        open_doc(&ws, &uri, al_code);
        let range = Range {
            start: super::super::Position {
                line: cursor_line,
                character: 8,
            },
            end: super::super::Position {
                line: cursor_line,
                character: 8,
            },
        };
        let action = source_action_if_to_case(&ws, &uri, al_code, range)
            .expect("if-to-case action should be offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "if_to_case",
        );
        let new_text = action.edit.as_ref().unwrap().changes[0].1[0]
            .new_text
            .clone();
        (updated, new_text)
    }

    /// The replacement range used to end at `(last_row + 1, col 0)`, which
    /// deleted whatever followed the if-statement on its last line — including
    /// the statement's own `;` — so the converted procedure no longer parsed.
    #[test]
    fn if_to_case_keeps_trailing_code_and_semicolon() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two')
        else if x = 3 then
            Message('three');
        Message('after');
    end;
}
"#;
        let (updated, _) = convert(al_code, "file:///test/IfTrailing.al", 4);
        assert!(
            updated.contains("Message('after');"),
            "code after the if-statement must survive: {updated}"
        );
        assert!(
            updated.contains("end;"),
            "the statement's terminating ';' must survive: {updated}"
        );
    }

    /// The if-statement is followed by another statement on the *same* line,
    /// which the old full-line replacement range silently deleted.
    #[test]
    fn if_to_case_does_not_delete_trailing_statement_on_the_same_line() {
        let al_code = "codeunit 50100 \"My Codeunit\"\n{\n    procedure DoStuff(x: Integer)\n    begin\n        if x = 1 then\n            Message('one')\n        else if x = 2 then\n            Message('two')\n        else if x = 3 then\n            Message('three'); Message('tail');\n    end;\n}\n";
        let (updated, _) = convert(al_code, "file:///test/IfSameLineTail.al", 4);
        assert!(
            updated.contains("Message('tail');"),
            "trailing statement on the same line must survive: {updated}"
        );
    }

    #[test]
    fn if_to_case_result_with_begin_end_bodies_reparses_and_keeps_nesting() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then begin
            Message('one');
            if x > 0 then
                Message('positive');
        end else if x = 2 then begin
            Message('two');
        end else if x = 3 then begin
            Message('three');
        end;
    end;
}
"#;
        let (updated, new_text) = convert(al_code, "file:///test/IfNested.al", 4);
        assert!(updated.contains("case x of"), "{updated}");
        let inner = new_text
            .lines()
            .find(|l| l.contains("Message('positive')"))
            .expect("nested statement present");
        let outer = new_text
            .lines()
            .find(|l| l.contains("Message('one')"))
            .expect("outer statement present");
        assert!(
            inner.len() - inner.trim_start().len() > outer.len() - outer.trim_start().len(),
            "nested indentation must be preserved:\n{new_text}"
        );
    }

    #[test]
    fn if_to_case_with_else_reparses_cleanly() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two')
        else if x = 3 then
            Message('three')
        else
            Message('default');
    end;
}
"#;
        let (updated, _) = convert(al_code, "file:///test/IfElseApply.al", 4);
        assert!(updated.contains("else"), "{updated}");
    }
}
