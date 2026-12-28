use quick_xml::escape::escape;
use url::Url;

use super::{detect_indent, single_edit_ws};
use super::{CodeActionEntry, CodeActionKind, Position, Range, TextEdit};

pub(super) fn line_ending(text: &str) -> &'static str {
    if text
        .split_once('\n')
        .is_some_and(|(line, _)| line.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    }
}

fn insert(at: Position, new_text: String) -> TextEdit {
    TextEdit {
        range: Range { start: at, end: at },
        new_text,
    }
}

pub(super) fn source_action_add_doc_comment(
    uri: &Url,
    text: &str,
    declaration: tree_sitter::Node<'_>,
) -> Option<CodeActionEntry> {
    let before = text.get(..declaration.start_byte())?;
    let (previous, indent) = before.rsplit_once('\n').unwrap_or(("", before));
    if !indent.trim().is_empty()
        || previous
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.trim_start().starts_with("///"))
    {
        return None;
    }
    let procedure = al_syntax::procedure_info(declaration, text.as_bytes())?;
    if procedure.name.is_empty() {
        return None;
    }
    let eol = line_ending(text);
    let name = escape(procedure.name);
    let mut doc = format!(
        "{indent}/// <summary>{eol}{indent}/// Description for {name}.{eol}{indent}/// </summary>{eol}"
    );
    let mut remarks = String::new();
    for param in procedure.parameters {
        // alc also lexes the name attribute as AL. Even the semicolon in
        // &amp; triggers AL0647 there. Keep unusual names in XML text,
        // preserving ordinary parameter tags for signature help.
        if param
            .name
            .chars()
            .all(|c| c.is_alphabetic() || c.is_ascii_digit() || " _.-(),:%/".contains(c))
        {
            doc.push_str(&format!(
                "{indent}/// <param name=\"{}\">Description.</param>{eol}",
                param.name
            ));
        } else {
            remarks.push_str(&format!(
                "{indent}/// Description for {}.{eol}",
                escape(param.name)
            ));
        }
    }
    if procedure.return_type.is_some() {
        doc.push_str(&format!(
            "{indent}/// <returns>Description of return value.</returns>{eol}"
        ));
    }
    if !remarks.is_empty() {
        doc.push_str(&format!(
            "{indent}/// <remarks>{eol}{remarks}{indent}/// </remarks>{eol}"
        ));
    }
    let start = Position {
        line: procedure.range.start_point.row as u32,
        character: 0,
    };
    Some(CodeActionEntry {
        title: "Add procedure documentation".to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![insert(start, doc)])),
        is_preferred: false,
    })
}

pub(super) fn source_action_add_region(
    uri: &Url,
    text: &str,
    range: Range,
) -> Option<CodeActionEntry> {
    // Zed ends a whole-line selection at column zero of the following
    // line. A partial selection still wraps the line containing its end.
    let selection_end = if range.end.character == 0 && range.end.line > range.start.line {
        range.end.line
    } else {
        range.end.line.saturating_add(1)
    };
    let (row, last) = text
        .split_inclusive('\n')
        .enumerate()
        .take(selection_end as usize)
        .last()?;
    if row < range.start.line as usize {
        return None;
    }
    let indent = detect_indent(text, range.start.line);
    let eol = line_ending(text);
    let start = Position {
        line: range.start.line,
        character: 0,
    };
    let region_start = insert(start, format!("{indent}#region MyRegion{eol}"));
    // There is no following line at an unterminated EOF. Put the newline
    // before the directive instead and preserve the file's EOF convention.
    let region_end = if last.ends_with('\n') {
        let next = Position {
            line: row as u32 + 1,
            character: 0,
        };
        insert(next, format!("{indent}#endregion{eol}"))
    } else {
        let end = Position {
            line: row as u32,
            character: al_syntax::byte_col_to_utf16_col(last, last.len()),
        };
        insert(end, format!("{eol}{indent}#endregion"))
    };
    Some(CodeActionEntry {
        title: "AL: Wrap in region".to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![region_start, region_end])),
        is_preferred: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn document(text: &str, line: u32) -> Option<String> {
        let tree = al_syntax::AlParser::parse_quick(text).tree;
        let uri = Url::parse("file:///test/Doc.al").unwrap();
        let pos = Position { line, character: 0 };
        let declaration = super::super::ActionCursor::at(text, pos)?
            .scope(&tree)
            .procedure?;
        let action = source_action_add_doc_comment(&uri, text, declaration)?;
        Some(super::super::test_support::assert_action_applies_cleanly(
            text,
            &action,
            "document procedure",
        ))
    }

    #[test]
    fn documentation_uses_the_declaration_not_punctuation_inside_quotes() {
        let source = r#"codeunit 50141 Driver
{
    procedure "Post & Ship"(var "A & B": Text; Count: Integer) Done: Boolean
    begin
        Done := Count > 0;
    end;

    procedure Sum("A): End": Integer; "Qty; units": Integer)
    begin
    end;
}"#;
        let post = document(source, 4).unwrap();
        assert!(post.contains("Description for Post &amp; Ship."));
        assert!(post.contains(r#"<param name="Count">"#));
        assert!(post.contains("<remarks>\n    /// Description for A &amp; B."));
        assert!(post.contains("<returns>"));
        let sum = document(source, 7).unwrap();
        assert!(sum.contains(r#"<param name="A): End">"#));
        assert!(sum.contains("<remarks>\n    /// Description for Qty; units."));
        assert!(!sum.contains("<returns>"));
    }

    #[test]
    fn documentation_precedes_attributes_and_never_duplicates_existing_comments() {
        let source = r#"codeunit 50141 Driver
{
    [TryFunction]
    local procedure TryDeliver(Count: Integer)
    begin
        Message('📦  %1', Count);
    end;

    /// <summary>Comment to keep.</summary>
    [IntegrationEvent(false, false)]
    local procedure OnAfterDeliver(var IsHandled: Boolean)
    begin
    end;
}"#;
        let text = document(source, 3).unwrap();
        assert!(text.contains("Description.</param>\n    [TryFunction]"));
        assert!(document(&text, 7).is_none());
        assert!(document(source, 10).is_none());
        assert!(document(source, 0).is_none());
    }

    #[test]
    fn an_invalid_selection_cannot_insert_a_region_outside_the_buffer() {
        let uri = Url::parse("file:///test/Region.al").unwrap();
        let pos = Position {
            line: 5,
            character: 2,
        };
        assert!(source_action_add_region(
            &uri,
            "codeunit 50100 T {}",
            Range {
                start: pos,
                end: pos
            }
        )
        .is_none());
    }

    /// `source_action_add_region` used unchecked u32 arithmetic. A malformed
    /// client sending `range.end.line == u32::MAX` would panic in debug builds
    /// or wrap to 0 in release. With saturating_add the endregion edit clamps
    /// at u32::MAX.
    #[test]
    fn source_action_add_region_does_not_overflow_on_max_line() {
        let al_code = "codeunit 50100 T { }\n";
        let uri = Url::parse("file:///test/Region.al").unwrap();
        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 0,
            },
            end: super::super::Position {
                line: u32::MAX,
                character: 0,
            },
        };
        let action = source_action_add_region(&uri, al_code, range);
        assert!(action.is_some(), "Region action should still be produced");
    }

    /// The action used to emit `//region` / `//endregion`, which is a plain
    /// comment rather than AL's `#region` directive — it does not fold and does
    /// not match the documented behavior.
    #[test]
    fn wrap_in_region_emits_al_region_directives() {
        let al_code = "codeunit 50100 T\n{\n    procedure A()\n    begin\n    end;\n}\n";
        let uri = Url::parse("file:///test/Region2.al").unwrap();
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 0,
            },
            end: super::super::Position {
                line: 4,
                character: 0,
            },
        };
        let action = source_action_add_region(&uri, al_code, range).expect("region action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "wrap_in_region",
        );
        assert!(updated.contains("#region MyRegion"), "{updated}");
        assert!(updated.contains("#endregion"), "{updated}");
        assert!(
            !updated.contains("//region"),
            "must not emit a plain comment: {updated}"
        );
    }

    /// Editors report a whole-line drag of lines 2-4 as
    /// `end = {line: 5, character: 0}`. Adding 1 to that wraps line 5 too.
    #[test]
    fn wrap_in_region_does_not_swallow_the_line_after_a_whole_line_selection() {
        let al_code =
            "codeunit 50100 T\n{\n    procedure A()\n    begin\n    end;\n\n    procedure B()\n    begin\n    end;\n}\n";
        let uri = Url::parse("file:///test/Region3.al").unwrap();
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 0,
            },
            end: super::super::Position {
                line: 5,
                character: 0,
            },
        };
        let action = source_action_add_region(&uri, al_code, range).expect("region action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "wrap_in_region whole-line selection",
        );
        assert_eq!(
            updated,
            "codeunit 50100 T\n{\n    #region MyRegion\n    procedure A()\n    begin\n    end;\n    #endregion\n\n    procedure B()\n    begin\n    end;\n}\n"
        );
    }

    /// A selection that stops mid-line still has to include that line.
    #[test]
    fn wrap_in_region_includes_the_line_a_partial_selection_ends_on() {
        let al_code = "codeunit 50100 T\n{\n    procedure A()\n    begin\n    end;\n}\n";
        let uri = Url::parse("file:///test/Region4.al").unwrap();
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 4,
                character: 8,
            },
        };
        let action = source_action_add_region(&uri, al_code, range).expect("region action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "wrap_in_region partial selection",
        );
        assert_eq!(
            updated,
            "codeunit 50100 T\n{\n    #region MyRegion\n    procedure A()\n    begin\n    end;\n    #endregion\n}\n"
        );
    }

    /// A selection running past the end of the document must not place
    /// `#endregion` beyond the last line, where the edit would be dropped.
    #[test]
    fn wrap_in_region_clamps_to_the_document_line_count() {
        let al_code = "codeunit 50100 T\n{\n    procedure A()\n    begin\n    end;\n}\n";
        let uri = Url::parse("file:///test/Region5.al").unwrap();
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 0,
            },
            end: super::super::Position {
                line: 9_999,
                character: 0,
            },
        };
        let action = source_action_add_region(&uri, al_code, range).expect("region action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "wrap_in_region past the end",
        );
        assert!(updated.ends_with("}\n    #endregion\n"), "{updated}");
    }
}
