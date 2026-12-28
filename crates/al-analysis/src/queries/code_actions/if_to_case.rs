//! If-to-case conversion source action.

use al_syntax::IdentifierText;
use url::Url;

#[cfg(test)]
use super::Range;
use super::{detect_indent, single_edit_ws};
use super::{CodeActionEntry, CodeActionKind, TextEdit};

/// [`source_action_if_to_case_in`] with the document's current text and tree, for tests.
#[cfg(test)]
pub(super) fn source_action_if_to_case(
    workspace: &al_workspace::Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Option<CodeActionEntry> {
    let (_, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let cursor = super::ActionCursor::at(text, range.start)?;
    source_action_if_to_case_in(uri, text, &tree, cursor.point)
}

pub(super) fn source_action_if_to_case_in(
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    point: tree_sitter::Point,
) -> Option<CodeActionEntry> {
    let root = tree.root_node();
    let source = text.as_bytes();
    let if_node = find_outermost_if_at_point(root, point)?;

    if if_node.has_error() || al_syntax::binding::with_records(if_node).next().is_some() {
        return None;
    }

    let mut branches = Vec::new();
    let mut current = if_node;
    let else_body = loop {
        let condition = current.child_by_field_name("condition")?;
        let (selector, label) = extract_equality_operands(condition, source)?;
        let body = current.child_by_field_name("consequence")?;
        branches.push((selector, label, body));

        let Some(alt) = current.child_by_field_name("alternative") else {
            break None;
        };
        // Only follow the alternative, never an if nested in the consequence.
        let inner = alt.child(0)?;
        if alt.child_count() != 1 || inner.kind() != "if_statement" {
            break Some(alt);
        }
        current = inner;
    };
    if branches.len() < 3 {
        return None;
    }

    // A bare AL name can call a parameterless procedure. Only collapse
    // repeated evaluations when the name resolves to a variable.
    let var_name = branches[0].0;
    let name = var_name.unquote_identifier();
    let range = al_syntax::ts_range_to_syntax(&if_node.range(), source);
    let resolver = al_syntax::TypeResolver::new(tree, text);
    let variable = resolver.resolve_type(&name, range.start)?;
    if variable.scope == al_syntax::VariableScope::Global
        && !resolver.implicit_records(if_node).is_empty()
    {
        return None;
    }
    let selector_type = variable.type_keyword().to_ascii_lowercase();
    let mut seen = std::collections::HashSet::new();
    for &(selector, label, _) in &branches {
        if !name.is_identifier(&selector.unquote_identifier())
            || !seen.insert(label_key(label, &selector_type)?)
        {
            return None;
        }
    }

    // Rebuilding the chain discards interstitial comments and directives,
    // and reindenting multiline verbatim strings changes their contents.
    if !al_syntax::walk_tree_until(if_node, &mut |n| {
        !n.is_extra()
            && (n.kind() != "verbatim_string" || n.start_position().row == n.end_position().row)
    }) {
        return None;
    }

    let indent = detect_indent(text, if_node.start_position().row as u32);
    let inner_indent = format!("{}    ", indent);
    let body_indent = format!("{}        ", indent);

    // The first line replaces the `if` in place, so it must not re-emit the
    // statement's own indentation.
    let mut case_text = format!("case {} of\n", var_name);
    for (_, value, body) in branches {
        case_text.push_str(&format!("{}{}:\n", inner_indent, value));
        push_branch_body(&mut case_text, text, body, &body_indent)?;
    }
    if let Some(eb) = else_body {
        case_text.push_str(&format!("{}else\n", inner_indent));
        push_branch_body(&mut case_text, text, eb, &body_indent)?;
    }
    // No trailing newline: the replaced range stops at the end of the
    // `if_statement` node, so the statement's own `;` (which the grammar puts
    // *outside* the node) and anything else on that line stay intact.
    case_text.push_str(&format!("{}end", indent));

    let edit = TextEdit {
        range: range.into(),
        new_text: case_text.replace('\n', super::doc_region::line_ending(text)),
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
/// The node starts after its indentation, or after an inline `then`. Shift
/// continuation lines by the indentation of that source line. The shallowest
/// continuation may itself be nested (e.g. the sole statement of a loop).
fn push_branch_body(
    out: &mut String,
    text: &str,
    node: tree_sitter::Node,
    body_indent: &str,
) -> Option<()> {
    let start = node.start_byte();
    let prefix = &text[start - node.start_position().column..start];
    let body = node.utf8_text(text.as_bytes()).ok()?.trim_end();
    // An inline block may close further left than the line it starts on.
    let indent = std::iter::once(prefix)
        .chain(body.lines().skip(1).filter(|line| !line.trim().is_empty()))
        .map(|line| &line[..line.len() - line.trim_start().len()])
        .min_by_key(|indent| indent.len())?;
    for (index, line) in body.lines().enumerate() {
        if index != 0 {
            out.push('\n');
        }
        if !line.trim().is_empty() {
            out.push_str(body_indent);
            out.push_str(
                line.strip_prefix(indent)
                    .unwrap_or_else(|| line.trim_start())
                    .trim_end(),
            );
        }
    }
    // The surrounding statement list normally owns the terminating semicolon.
    if !body.ends_with(';') {
        out.push(';');
    }
    out.push('\n');
    Some(())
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

/// The grammar stores all binary operators in a flat expression. Accept
/// exactly one equality, with a bare name on either side and a literal opposite.
fn extract_equality_operands<'a>(
    node: tree_sitter::Node,
    source: &'a [u8],
) -> Option<(&'a str, &'a str)> {
    if node.child_count() != 3 || node.child(1)?.utf8_text(source).ok()? != "=" {
        return None;
    }
    let left = node.child(0)?;
    let right = node.child(2)?;
    for (mut selector, label) in [(left, right), (right, left)] {
        while selector.child_count() == 1 {
            selector = selector.child(0)?;
        }
        if matches!(selector.kind(), "identifier" | "quoted_identifier") {
            return Some((
                selector.utf8_text(source).ok()?,
                label.utf8_text(source).ok()?,
            ));
        }
    }
    None
}

/// Keep the original spelling in the edit. Compare numbers without rounding
/// so 01, 1.0 and 1 cannot produce overlapping case arms.
fn label_key(label: &str, selector_type: &str) -> Option<String> {
    // Rust integer parsing accepts a leading plus, but the AL scanner
    // only recognises a minus as the sign of a case label.
    if label.starts_with('+') {
        return None;
    }
    match selector_type {
        "char" if al_syntax::is_char_literal(label) => Some(label.to_owned()),
        "text" | "code" => {
            let value = label.strip_prefix('\'')?.strip_suffix('\'')?;
            Some(if selector_type == "code" {
                value.trim().to_uppercase()
            } else {
                value.to_owned()
            })
        }
        "integer" => Some(label.parse::<i32>().ok()?.to_string()),
        "biginteger" => Some(
            label
                .trim_end_matches(['L', 'l'])
                .parse::<i64>()
                .ok()?
                .to_string(),
        ),
        "decimal" => {
            let unsigned = label.strip_prefix('-').unwrap_or(label);
            let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
            if whole.is_empty()
                || !whole
                    .bytes()
                    .chain(fraction.bytes())
                    .all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let whole = whole.trim_start_matches('0');
            let fraction = fraction.trim_end_matches('0');
            let negative = label.starts_with('-') && !(whole.is_empty() && fraction.is_empty());
            Some(format!("{negative}:{whole}.{fraction}"))
        }
        _ => None,
    }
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

    fn chain(conditions: [&str; 3]) -> String {
        let [a, b, c] = conditions;
        format!(
            "codeunit 50100 Probe\n{{\n    procedure RunIt(x: Integer; y: Integer; ok: Boolean)\n    begin\n        if {a} then Message('one') else if {b} then Message('two') else if {c} then Message('three') else Message('other'); Message('tail');\n    end;\n    local procedure NextValue(): Integer begin exit(1); end;\n}}\n"
        )
    }

    #[test]
    fn if_to_case_requires_one_stable_selector_and_distinct_literal_labels() {
        let unsafe_chains = [
            ["NextValue() = 1", "NextValue() = 2", "NextValue() = 3"],
            ["NextValue = 1", "NextValue = 2", "NextValue = 3"],
            ["x = 1", "X = 2", "1 = x"],
            ["x = 1", "x = 2", "x = 01"],
            ["x = 1", "x = 2 and ok", "x = 3"],
            ["x = 1", "x = 2", "x = 3 or ok"],
            ["x = 1", "x = y", "x = 3"],
            ["x = 1", "\"Y\" = 2", "x = 3"],
            ["x = 1", "x = 2", "x = 3 /*keep*/"],
        ]
        .map(chain);
        let stable = chain(["x = 1", "x = 2", "x = 3"]);
        for code in unsafe_chains.into_iter().chain([
            stable.replacen("then Message", "then /*keep*/ Message", 1),
            stable.replace("'one'", "@'one\n  two'"),
            stable
                .replace("x: Integer", "x: Decimal")
                .replace("x = 3", "x = 1.00"),
        ]) {
            let ws = Workspace::new();
            let uri = Url::parse("file:///test/Unsafe.al").unwrap();
            open_doc(&ws, &uri, &code);
            let pos = super::super::Position {
                line: 4,
                character: 8,
            };
            assert!(
                source_action_if_to_case(
                    &ws,
                    &uri,
                    &code,
                    Range {
                        start: pos,
                        end: pos
                    }
                )
                .is_none(),
                "{code}"
            );
        }
    }

    #[test]
    fn if_to_case_declines_unary_plus_labels() {
        let code = chain(["x = +1", "x = 2", "x = 3"]);
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Plus.al").unwrap();
        open_doc(&ws, &uri, &code);
        let pos = super::super::Position {
            line: 4,
            character: 8,
        };
        let range = Range {
            start: pos,
            end: pos,
        };
        assert!(source_action_if_to_case(&ws, &uri, &code, range).is_none());
    }

    #[test]
    fn if_to_case_keeps_loop_indentation_with_and_without_a_block() {
        let code = chain(["x = 1", "x = 2", "x = 3"])
            .replace(" else if ", "\n        else if ")
            .replace(
                "then Message('one')",
                "then\n            while ok do\n                Message('one')",
            )
            .replace(
                "then Message('two')",
                "then begin\n            while ok do\n                Message('two');\n        end",
            );
        let (updated, _) = convert(&code, "file:///test/Loops.al", 4);
        let expected = [
            "            1:",
            "                while ok do",
            "                    Message('one');",
            "            2:",
            "                begin",
            "                    while ok do",
            "                        Message('two');",
            "                end;",
            "            3:",
        ]
        .join("\n");
        assert!(updated.contains(&expected), "{updated}");
    }

    #[test]
    fn if_to_case_applies_at_utf16_cursor_preserving_literals_else_and_crlf() {
        let prefix = "        Message('🙂'); ";
        let code = chain(["x = 'a'", "'b' = \"X\"", "X = 'c''d'"])
            .replace("x: Integer", "x: Text")
            .replace("        if", &format!("{prefix}if"))
            .replace("'other'", "'🙂'")
            .replace('\n', "\r\n");
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Stable.al").unwrap();
        open_doc(&ws, &uri, &code);
        let pos = super::super::Position {
            line: 4,
            character: prefix.encode_utf16().count() as u32,
        };
        let action = source_action_if_to_case(
            &ws,
            &uri,
            &code,
            Range {
                start: pos,
                end: pos,
            },
        )
        .unwrap();
        let updated =
            super::super::test_support::assert_action_applies_cleanly(&code, &action, "if_to_case");
        let (before, _) = code.split_once("if x").unwrap();
        let (_, after) = code.split_once("; Message('tail')").unwrap();
        let expected = [
            "case x of",
            "            'a':",
            "                Message('one');",
            "            'b':",
            "                Message('two');",
            "            'c''d':",
            "                Message('three');",
            "            else",
            "                Message('🙂');",
            "        end; Message('tail')",
        ]
        .join("\r\n");
        assert_eq!(updated, format!("{before}{expected}{after}"));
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
