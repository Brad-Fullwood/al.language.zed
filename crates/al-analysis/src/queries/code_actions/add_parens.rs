//! Add-parentheses source action.

use crate::queries::definition::{enclosing_record_object, procedure_names_in_scope};
use crate::resolution::calls::{parameter_counts, select_overload, ProcedureLookup};
use crate::resolution::{self, AccessTarget, ResolvedMemberKind};
use al_syntax::IdentifierText;
use url::Url;

use super::single_edit_ws;
use super::{CodeActionEntry, CodeActionKind, Range, TextEdit};

pub(super) fn source_action_add_parens(
    workspace: &al_workspace::Workspace,
    uri: &Url,
    cursor: super::ActionCursor<'_>,
    text: &str,
    tree: &tree_sitter::Tree,
) -> Option<CodeActionEntry> {
    let line = cursor.line;
    let prefix = line.trim_end().strip_suffix(';')?.trim_end();
    let start = tree_sitter::Point::new(cursor.point.row, prefix.len() - prefix.trim_start().len());
    let end = tree_sitter::Point::new(cursor.point.row, prefix.len());

    // A line alone cannot distinguish a call from a continued assignment,
    // a block comment or inactive code. Require just this expression to be
    // a complete statement, even if the surrounding procedure is unfinished.
    let first = tree.root_node().descendant_for_point_range(start, start)?;
    let postfix = al_syntax::find_ancestor(first, |n| n.kind() == "postfix_expression")?;
    let statement = al_syntax::find_ancestor(postfix, |n| n.kind() == "expression_statement")?;
    if statement.start_position() != start
        || statement.end_position() != end
        || statement.has_error()
        || postfix.byte_range() != statement.byte_range()
        || !is_callable_identifier_path(postfix, text)
    {
        return None;
    }

    let range = al_syntax::ts_range_to_syntax(&postfix.range(), text.as_bytes());
    let source = text.as_bytes();
    let bare = postfix.named_child_count() == 1;
    let last = postfix.named_child(postfix.named_child_count().checked_sub(1)?)?;
    let callee = if bare {
        first
    } else {
        last.child_by_field_name("member")?.named_child(0)?
    };
    let name = al_syntax::node_text_clean(callee, source)?;
    let resolver = al_syntax::TypeResolver::new(tree, text);
    if bare && resolver.resolve_type(&name, range.start).is_some() {
        return None;
    }

    // The open table need not have been indexed yet. Its own procedures
    // take precedence over fields, including through Rec and xRec.
    let table = enclosing_record_object(callee);
    let own = bare
        || (postfix.named_child_count() == 2
            && match first.utf8_text(source).ok()?.identifier_key().as_str() {
                "this" => true,
                "rec" | "xrec" => table.is_some(),
                _ => false,
            });
    let local = if own {
        select_overload(
            procedure_names_in_scope(tree, source, &name, callee).into_iter(),
            ProcedureLookup::Call(Some(0)),
            false,
            |name| name.parent(),
        )
        .ok()?
    } else {
        None
    };
    if let Some(procedure) = local {
        // Navigation accepts a sole declaration regardless of arity. An
        // edit inserting () must also fit that declaration's parameters.
        if !parameter_counts(procedure.parent()?)?.contains(&0) {
            return None;
        }
    } else {
        if own
            && table
                .is_some_and(|object| resolution::find_field_under(text, object, &name).is_some())
        {
            return None;
        }
        let at = al_syntax::ts_range_to_syntax(&callee.range(), source)
            .start
            .into();
        let member =
            match resolution::access_target(workspace, uri, text, tree, &resolver, callee, at)
                .ok()?
            {
                Some(AccessTarget::Member {
                    receiver,
                    name,
                    via,
                }) => via
                    .resolve(workspace, uri, &receiver, &name, Some(0), at)
                    .ok()?,
                Some(AccessTarget::SectionName | AccessTarget::UnresolvedReceiver) => return None,
                None => None,
            };
        // Keep incomplete calls such as MyHelper and Rec.Modify. A quoted
        // member without a binding could instead be a field such as "No.".
        match member.map(|m| m.kind) {
            Some(
                ResolvedMemberKind::Procedure { .. } | ResolvedMemberKind::BuiltinMethod { .. },
            ) => {}
            None if bare || callee.kind() != "quoted_identifier" => {}
            _ => return None,
        }
    }

    let position = range.end.into();
    let edit = TextEdit {
        range: Range {
            start: position,
            end: position,
        },
        new_text: "()".to_string(),
    };

    Some(CodeActionEntry {
        title: "Add parentheses to method call".to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: false,
    })
}

/// Statement words that terminate with a bare `;` and can never appear in a
/// call at all.
///
/// `is_keyword` (grammar-derived) already covers `end`, `begin`, `break`,
/// `exit`, `var`, … but the AL grammar models these as built-ins or contextual
/// tokens rather than keywords. Appending `()` to any of them produces code
/// the compiler rejects.
const BARE_STATEMENT_WORDS: &[&str] = &["skip", "quit", "trap"];

/// Words that are not a call on their own but are the standard receivers of
/// one: `CurrPage.Update;` and `Rec.Modify;` are exactly the bare calls
/// AL0604 asks you to parenthesise.
const RECEIVER_WORDS: &[&str] = &[
    "rec",
    "xrec",
    "currpage",
    "currreport",
    "currxmlport",
    "this",
];

/// Use the grammar's name boundaries so dots and doubled quotes inside a
/// quoted name stay together. A final member can be a keyword (Rec.Count).
fn is_callable_identifier_path(postfix: tree_sitter::Node, text: &str) -> bool {
    let mut cursor = postfix.walk();
    let count = postfix.named_child_count();
    let mut parts = postfix.named_children(&mut cursor).enumerate();
    parts.all(|(index, part)| {
        let name = match part.kind() {
            "primary_expression" => part.named_child(0).filter(|n| n.kind() == "name"),
            "member_suffix" => part.child_by_field_name("member"),
            _ => None,
        };
        let Some(raw) = name.and_then(|n| n.utf8_text(text.as_bytes()).ok()) else {
            return false;
        };
        if raw.starts_with('"') {
            return !raw.unquote_identifier().is_empty();
        }
        let key = raw.identifier_key();
        let word = key.as_str();
        if word.is_empty()
            || BARE_STATEMENT_WORDS.contains(&word)
            || matches!(word, "true" | "false")
        {
            return false;
        }
        if index + 1 < count {
            RECEIVER_WORDS.contains(&word) || !al_syntax::language_data::is_keyword(word)
        } else {
            index > 0
                || (!RECEIVER_WORDS.contains(&word) && !al_syntax::language_data::is_keyword(word))
        }
    })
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

    fn paren_edit(code: &str, line: u32) -> Option<TextEdit> {
        paren_edit_in(Workspace::new(), code, line)
    }

    fn paren_edit_in(ws: Workspace, code: &str, line: u32) -> Option<TextEdit> {
        let uri = Url::parse("file:///test/BareCall.al").unwrap();
        open_doc(&ws, &uri, code);
        let start = super::super::Position { line, character: 0 };
        let mut actions = source_actions(&ws, &uri, Range { start, end: start })
            .into_iter()
            .filter(|a| a.title == "Add parentheses to method call");
        let action = actions.next()?;
        assert!(actions.next().is_none());
        let edit = action.edit.unwrap();
        assert_eq!(edit.changes.len(), 1);
        let (target, edits) = &edit.changes[0];
        assert_eq!(target, &uri);
        assert_eq!(edits.len(), 1);
        Some(edits[0].clone())
    }

    #[test]
    fn fields_are_not_calls_but_a_same_named_procedure_wins() {
        let code = r#"table 50100 Sample
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Run It"; Integer) { }
    }
    procedure Caller()
    begin
        "No.";
        Rec."No.";
        xRec."No.";
        Unknown."Other Field";
        "Run It";
        Rec."Run It";
    end;
    procedure "Run It"()
    begin
    end;
}"#;
        for line in [9, 10, 11, 12] {
            assert!(paren_edit(code, line).is_none(), "field on line {line}");
        }
        let required = code.replace(
            r#"procedure "Run It"()"#,
            r#"procedure "Run It"(Required: Integer)"#,
        );
        for line in [13, 14] {
            assert!(paren_edit(code, line).is_some(), "procedure on line {line}");
            assert!(
                paren_edit(&required, line).is_none(),
                "required argument on line {line}"
            );
        }
    }

    #[test]
    fn another_record_uses_its_own_fields() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        for member in ["Amount", r#""No.""#] {
            let ws = workspace_with(vec![table_entry(
                50101,
                "OtherTable",
                vec![field(1, "Amount", "Integer"), field(2, "No.", "Code")],
            )]);
            let code = format!("codeunit 50100 Sample\n{{\nprocedure Caller()\nvar\n    Other: Record OtherTable;\nbegin\n    Other.{member};\nend;\n}}");
            assert!(paren_edit_in(ws, &code, 6).is_none(), "{member}");
        }
    }

    #[test]
    fn only_standalone_active_calls_are_edited() {
        for body in [
            "/*\n    Commit;\n*/",
            "#if NEVER_DEFINED\n    Commit;\n#endif",
            "Amount :=\n    Amount;",
            "Amount :=\n    Rec.Amount;",
            "Amount :=\n    123.45;",
            "\n    Amount;",
            "\n    123;",
            "\n    true;",
            "\n    false;",
            "\n    this;",
            "\n    'Commit';",
            "\n    Commit();",
        ] {
            let code = format!(
                "codeunit 50100 Sample\n{{\nprocedure Caller()\nvar\n    Amount: Integer;\nbegin\n{body}\nend;\n}}"
            );
            assert!(paren_edit(&code, 7).is_none(), "{body}");
        }
    }

    #[test]
    fn insert_at_end_of_call_before_whitespace_in_utf16() {
        for call in ["Commit", r#""Café 😀.Test""X""#, r#""Quoted.Name".Modify"#] {
            let code = format!(
                "codeunit 50100 Sample\r\n{{\r\nprocedure Caller()\r\nbegin\r\n    if true then\r\n        {call}  \t;\r\nend;\r\n}}"
            );
            let edit = paren_edit(&code, 5).unwrap_or_else(|| panic!("{call}"));
            assert_eq!(edit.new_text, "()");
            assert_eq!(edit.range.start, edit.range.end);
            assert_eq!(edit.range.start.line, 5);
            assert_eq!(
                edit.range.start.character,
                8 + call.encode_utf16().count() as u32
            );
        }
    }

    #[test]
    fn incomplete_surrounding_object_keeps_the_call_action() {
        let code = "codeunit 50100 Sample\n{\nprocedure Caller()\nbegin\n    MyHelper;\nend;";
        assert_eq!(paren_edit(code, 4).unwrap().new_text, "()");
    }

    #[test]
    fn add_parens_offered_for_call_without_parens() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure Caller()
    begin
        Commit;
    end;
}
"#;
        let uri = Url::parse("file:///test/AddParens.al").unwrap();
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
        let paren_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("parentheses") || a.title.contains("()"))
            .collect();

        assert!(
            !paren_actions.is_empty(),
            "Should offer 'Add parentheses' action"
        );
    }

    #[test]
    fn add_parens_not_offered_when_already_has_parens() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure Caller()
    begin
        Commit();
    end;
}
"#;
        let uri = Url::parse("file:///test/AddParens2.al").unwrap();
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
        let paren_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("parentheses") || a.title.contains("()"))
            .collect();

        assert!(
            paren_actions.is_empty(),
            "Should NOT offer when already has ()"
        );
    }

    /// The bare-call heuristic used to accept any word-only line ending in
    /// `;`, so a cursor on `end;` / `break;` / `exit;` offered an action whose
    /// edit produced `end();` and corrupted the file.
    #[test]
    fn add_parens_not_offered_for_keyword_statements() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure Caller()
    var
        i: Integer;
    begin
        for i := 1 to 10 do begin
            if i = 3 then
                break;
            if i = 4 then
                exit;
        end;
    end;
}
"#;
        let uri = Url::parse("file:///test/AddParensKeywords.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // `break;` (line 8), `exit;` (line 10), `end;` (lines 11/12/13)
        for line in [8u32, 10, 11, 12, 13] {
            let range = Range {
                start: super::super::Position {
                    line,
                    character: 12,
                },
                end: super::super::Position {
                    line,
                    character: 12,
                },
            };
            let actions = source_actions(&ws, &uri, range);
            let paren_actions: Vec<_> = actions
                .iter()
                .filter(|a| a.title.contains("parentheses"))
                .collect();
            assert!(
                paren_actions.is_empty(),
                "keyword statement on line {line} ({:?}) must not be offered parentheses",
                al_code.lines().nth(line as usize)
            );
        }
    }

    /// `Rec`/`CurrPage` are not calls on their own, but they are the receivers
    /// of the most common AL0604 targets. Rejecting a whole path because one
    /// segment is on that list suppressed the action exactly where it is
    /// wanted.
    #[test]
    fn add_parens_offered_for_member_calls_on_rec_and_currpage() {
        for (call, member) in [
            ("CurrPage.Update", "CurrPage.Update()"),
            ("Rec.Modify", "Rec.Modify()"),
            ("Rec.Insert", "Rec.Insert()"),
            ("xRec.Delete", "xRec.Delete()"),
            ("Rec.Count", "Rec.Count()"),
        ] {
            let ws = Workspace::new();
            let al_code = format!(
                "page 50100 \"My Page\"\n{{\n    procedure Caller()\n    begin\n        {call};\n    end;\n}}\n"
            );
            let uri = Url::parse(&format!(
                "file:///test/AddParens{}.al",
                call.replace('.', "")
            ))
            .unwrap();
            open_doc(&ws, &uri, &al_code);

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
            let action = actions
                .iter()
                .find(|a| a.title.contains("parentheses"))
                .unwrap_or_else(|| panic!("{call}; must be offered parentheses"));
            let updated =
                super::super::test_support::assert_action_applies_cleanly(&al_code, action, call);
            assert!(updated.contains(&format!("{member};")), "{updated}");
        }
    }

    /// The receiver words are still not calls when they stand alone.
    #[test]
    fn add_parens_not_offered_for_a_bare_receiver_word() {
        for word in ["Rec", "CurrPage", "skip", "quit"] {
            let ws = Workspace::new();
            let al_code = format!(
                "page 50100 \"My Page\"\n{{\n    procedure Caller()\n    begin\n        {word};\n    end;\n}}\n"
            );
            let uri = Url::parse(&format!("file:///test/AddParensBare{word}.al")).unwrap();
            open_doc(&ws, &uri, &al_code);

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
            assert!(
                !actions.iter().any(|a| a.title.contains("parentheses")),
                "`{word};` alone is not a call"
            );
        }
    }

    #[test]
    fn add_parens_edit_reparses_cleanly() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure Caller()
    begin
        Commit;
    end;
}
"#;
        let uri = Url::parse("file:///test/AddParensApply.al").unwrap();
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
        let action = actions
            .iter()
            .find(|a| a.title.contains("parentheses"))
            .expect("add-parens action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            action,
            "add_parens",
        );
        assert!(updated.contains("Commit();"), "got: {updated}");
    }
}
