//! Lift redundant ApplicationArea overrides on a page or report.

use super::sections::{insert_property, property_name, remove_property, single_value};
use super::{single_edit_ws, CodeActionEntry, CodeActionKind};
use url::Url;

/// Page and report extensions cannot set this property at the object level.
/// Only lift literal overrides from controls in the selected object.
pub(super) fn source_action_set_application_area(
    uri: &Url,
    text: &str,
    object: tree_sitter::Node<'_>,
) -> Option<CodeActionEntry> {
    if !matches!(
        object.child_by_field_name("kind")?.kind(),
        "kw_page" | "kw_report"
    ) {
        return None;
    }
    let body = object.child_by_field_name("body")?;
    if body.has_error() {
        return None;
    }

    // The scanner can put #if inside one assignment and #else inside the
    // next. Inspect the entire declaration, excluding wrappers around it.
    if text.get(object.byte_range())?.contains('#')
        && !al_syntax::walk_tree_until(object, &mut |node| match node.kind() {
            "inactive_code" => false,
            "directive" => {
                let Ok(raw) = node.utf8_text(text.as_bytes()) else {
                    return false;
                };
                // al_syntax's directive_parts is crate-private. The scanner
                // permits whitespace between the hash and the keyword.
                let word = raw
                    .trim_start()
                    .trim_start_matches('#')
                    .trim_start()
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .next()
                    .unwrap_or_default();
                !["if", "elif", "else", "endif"]
                    .iter()
                    .any(|v| word.eq_ignore_ascii_case(v))
            }
            _ => true,
        })
    {
        return None;
    }

    let mut pending = vec![(body, None)];
    let mut edits = Vec::new();
    while let Some((current, section)) = pending.pop() {
        let mut area = None;
        let mut cursor = current.walk();
        for child in current.named_children(&mut cursor) {
            match child.kind() {
                "object_section" => {
                    let keyword = child
                        .child_by_field_name("keyword")?
                        .utf8_text(text.as_bytes())
                        .ok()?;
                    pending.push((child.child_by_field_name("body")?, Some(keyword)));
                }
                "property_assignment"
                    if property_name(child, text)?.eq_ignore_ascii_case("ApplicationArea") =>
                {
                    if section.is_none() || area.is_some() {
                        return None;
                    }
                    area = Some(child);
                }
                _ => {}
            }
        }
        let Some(keyword) = section else {
            continue;
        };
        let matches = |kinds: &[&str]| kinds.iter().any(|kind| keyword.eq_ignore_ascii_case(kind));
        if matches(&["field", "action", "part", "systempart", "usercontrol"]) {
            // A new default would also change siblings with no direct override.
            let property = area?;
            if single_value(property, text).is_some_and(|v| v.eq_ignore_ascii_case("All")) {
                edits.push(remove_property(text, property));
            }
        } else if matches(&["chartpart", "label", "customaction", "fileuploadaction"]) {
            // These also accept ApplicationArea in the AL property catalogue.
            // Require an override without expanding the set of edits we offer.
            area?;
        } else if area.is_some() {
            // A nested default (e.g. on a request page) makes inheritance ambiguous.
            return None;
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.push(insert_property(text, body, "ApplicationArea = All;")?);
    edits.sort_unstable_by_key(|e| (e.range.start.line, e.range.start.character));

    Some(CodeActionEntry {
        title: "Set ApplicationArea = All on object and remove redundant field overrides"
            .to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, edits)),
        is_preferred: false,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{source_actions, test_support::open_doc, Range};
    use super::*;
    use al_workspace::Workspace;

    fn apply_area(source: &str, at: &str) -> Option<String> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Areas.al").unwrap();
        open_doc(&ws, &uri, source);
        let prefix = source.split_once(at).unwrap().0;
        let pos = super::super::Position {
            line: prefix.matches('\n').count() as u32,
            character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let actions = source_actions(
            &ws,
            &uri,
            Range {
                start: pos,
                end: pos,
            },
        );
        let mut matching = actions
            .iter()
            .filter(|a| a.title.contains("ApplicationArea"));
        let action = matching.next()?;
        assert!(matching.next().is_none());
        Some(super::super::test_support::assert_action_applies_cleanly(
            source,
            action,
            "ApplicationArea",
        ))
    }

    #[test]
    fn application_area_follows_the_selected_object_and_preserves_inline_properties() {
        let first = r#"page 50100 Before
{
    layout { area(Content) { field(Name; Rec.Name) {
        ApplicationArea = All;
    } } }
}
"#;
        let second = r#"page 50101 After
{
    // The opening brace in this comment is documentation: {
    layout { area(Content) {
        field(Name; Rec.Name) { Caption = '👋'; ApplicationArea = All; Editable = false; }
        field(Address; Rec.Address) { ApplicationArea = Basic; }
    } }
}
"#;
        let source = format!("{first}{second}");
        let updated = apply_area(&source, "Editable").unwrap();
        let expected = second
            .replacen("{\n", "{\n    ApplicationArea = All;\n", 1)
            .replace("ApplicationArea = All; Editable", "Editable");
        assert_eq!(updated, format!("{first}{expected}"));
        assert!(apply_area(&updated, "Editable").is_none());
    }

    #[test]
    fn application_area_preserves_a_namespace_comments_indent_and_crlf() {
        let source = "\u{feff}// Company { 😀\nnamespace Sales.Cards;\nusing System;\n\npage 50100 Card\n{ // root\n\tPageType = Card;\n\tlayout { area(Content) { field(Name; Rec.Name) {\n\t\tApplicationArea = All; // customer\n\t\tCaption = 'Company';\n\t} } }\n}\n".replace('\n', "\r\n");
        let expected = source
            .replace("\tPageType", "\tApplicationArea = All;\r\n\tPageType")
            .replace("ApplicationArea = All; // customer", "// customer");
        assert_eq!(apply_area(&source, "PageType").unwrap(), expected);
    }

    #[test]
    fn application_area_uses_the_actual_opening_brace_even_on_a_compact_card() {
        let source = "page 50100 Card\n{ PageType = Card;\n    layout\n    {\n        area(Content) { field(Name; Rec.Name) {\n            ApplicationArea = All;\n        } }\n    }\n}";
        let expected = source
            .replace("{ PageType", "{ ApplicationArea = All; PageType")
            .replace("            ApplicationArea = All;\n", "");
        assert_eq!(apply_area(source, "Card").unwrap(), expected);
    }

    #[test]
    fn application_area_does_not_turn_comments_or_conditional_defaults_into_edits() {
        let source = "page 50100 Card\n{\n    layout\n    { area(Content) { field(Name; Rec.Name) {\n        /*\n        ApplicationArea = All;\n        */\n        Caption = 'Keep this';\n    } } }\n}";
        assert!(apply_area(source, "Caption").is_none());
        let active = source
            .replace(
                "    layout",
                "#if OPTIONAL\n    ApplicationArea = Basic;\n#endif\n    layout",
            )
            .replace("Caption = 'Keep this';", "ApplicationArea = All;");
        assert!(apply_area(&active, "layout").is_none());
    }

    #[test]
    fn application_area_keeps_multi_value_and_commented_overrides() {
        let source = r#"page 50100 Card
{
    PageType = Card;
    actions
    {
        area(Processing)
        {
            action(Ship) { ApplicationArea = All, Basic; }
            action(Invoice) { ApplicationArea = /* company policy */ All; }
            action(Notify) { ApplicationArea = All; }
        }
    }
}"#;
        let updated = apply_area(source, "Notify").unwrap();
        let expected = source
            .replace("    PageType", "    ApplicationArea = All;\n    PageType")
            .replace(
                "action(Notify) { ApplicationArea = All; }",
                "action(Notify) { }",
            );
        assert_eq!(updated, expected);
    }

    #[test]
    fn application_area_requires_a_direct_override_on_every_inheriting_control() {
        for sibling in [
            "field(B; B) { }",
            "group(G) { field(B; B) { /* ApplicationArea = All; */ } }",
            "field(B; B) { Caption = 'ApplicationArea = Basic;'; }",
            "field(B; B) { ApplicationArea = Basic; ApplicationArea = All; }",
            "field(B; B) {\n#if not OPTIONAL\nApplicationArea = Basic;\n#endif\n}",
            "part(B; Details) { }",
            "label(B) { Caption = 'Title'; }",
            "\n#if OPTIONAL\nfield(B; B) { }\n#endif\n",
        ] {
            let layout = format!("layout {{ area(Content) {{ field(A; A) {{ ApplicationArea = All; }} {sibling} }} }}");
            for source in [
                format!("page 50100 Card {{ {layout} }}"),
                format!("report 50100 Listing {{ requestpage {{ {layout} }} }}"),
            ] {
                assert!(apply_area(&source, "field(A").is_none(), "{source}");
            }
        }
    }

    #[test]
    fn application_area_detects_conditionals_split_across_assignments() {
        let source = r#"page 50100 Card
{
    layout { area(Content) {
        field(A; A) { ApplicationArea = All; }
        field(B; B) { Caption = /* keep */
#  if not TEST
            'B'; ApplicationArea = Basic
#else
            'B'
#endif
            ;
        }
    } }
}"#;
        assert!(apply_area(source, "field(A").is_none());
    }

    #[test]
    fn application_area_preserves_outer_guards_regions_and_directive_text() {
        let source = r#"#if not TEST
page 50100 Card
{
    layout { area(Content) {
#region Options
        field(A; A) { ApplicationArea = All; }
        field(B; B) { Caption = '#if TEST'; ApplicationArea = /* #else */ Basic; }
#endregion
    } }
}
#endif"#;
        let expected = source
            .replace("    layout", "    ApplicationArea = All;\n    layout")
            .replace("field(A; A) { ApplicationArea = All; }", "field(A; A) { }");
        assert_eq!(apply_area(source, "field(A").unwrap(), expected);
    }

    #[test]
    fn application_area_checks_actions_outside_the_selected_layout() {
        let source = "page 50100 Card { layout { area(Content) { field(A; A) { ApplicationArea = All; } } } actions { area(Processing) { action(Go) { } } } }";
        assert!(apply_area(source, "field(A").is_none());
        let overridden =
            source.replace("action(Go) { }", "action(Go) { ApplicationArea = Basic; }");
        let expected = overridden
            .replace("Card { layout", "Card { ApplicationArea = All; layout")
            .replace("field(A; A) { ApplicationArea = All; }", "field(A; A) { }");
        assert_eq!(apply_area(&overridden, "field(A").unwrap(), expected);
    }

    #[test]
    fn application_area_is_not_editable_on_extensions() {
        for (declaration, section) in [
            (
                "pageextension 50100 AddOn extends Card",
                "layout\n    { addlast(General)",
            ),
            (
                "reportextension 50100 AddOn extends Listing",
                "requestpage\n    { layout { addlast(Options)",
            ),
        ] {
            let end = if declaration.starts_with("report") {
                "}"
            } else {
                ""
            };
            let source = format!("{declaration}\n{{\n    {section} {{\n        field(Detail; ShowDetail)\n        {{\n            ApplicationArea = All;\n        }}\n    }} }}{end}\n}}\n");
            assert!(apply_area(&source, "ShowDetail").is_none(), "{declaration}");
        }
    }

    #[test]
    fn application_area_lifts_report_request_fields_without_touching_the_dataset() {
        let source = "namespace Sales;\nreport 50100 Listing\n{\n    ProcessingOnly = true;\n    dataset { dataitem(P; Product) { column(Code; Code) { } } }\n    requestpage { layout { area(Content) { field(Detail; ShowDetail) { ApplicationArea = All; } } } }\n}\n";
        let expected = source
            .replace(
                "    ProcessingOnly",
                "    ApplicationArea = All;\n    ProcessingOnly",
            )
            .replace("{ ApplicationArea = All; }", "{ }");
        assert_eq!(apply_area(source, "ShowDetail").unwrap(), expected);
    }

    #[test]
    fn application_area_action_offered_on_page_with_field_override() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    layout
    {
        area(content)
        {
            field(Name; Rec.Name)
            {
                ApplicationArea = All;
                Caption = 'Name';
            }
            field(Address; Rec.Address)
            {
                ApplicationArea = All;
                Caption = 'Address';
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPageAA.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 8,
                character: 16,
            },
            end: super::super::Position {
                line: 8,
                character: 16,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let aa_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("applicationarea"))
            .collect();

        assert!(
            !aa_actions.is_empty(),
            "Should offer ApplicationArea action"
        );

        let edit = aa_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];

        let insert_edits: Vec<_> = edits.iter().filter(|e| !e.new_text.is_empty()).collect();
        let remove_edits: Vec<_> = edits.iter().filter(|e| e.new_text.is_empty()).collect();

        assert!(
            !insert_edits.is_empty(),
            "Should insert object-level ApplicationArea"
        );
        assert!(
            !remove_edits.is_empty(),
            "Should remove field-level ApplicationArea properties"
        );

        let inserted = &insert_edits[0].new_text;
        assert!(
            inserted.to_lowercase().contains("applicationarea"),
            "Inserted text should set ApplicationArea"
        );
        assert!(inserted.contains("All"), "Should set ApplicationArea = All");
    }

    #[test]
    fn application_area_action_not_offered_when_object_already_has_property() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    ApplicationArea = All;

    layout
    {
        area(content)
        {
            field(Name; Rec.Name)
            {
                ApplicationArea = All;
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPageAAExists.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 10,
                character: 16,
            },
            end: super::super::Position {
                line: 10,
                character: 16,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let aa_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("applicationarea"))
            .collect();

        assert!(
            aa_actions.is_empty(),
            "Should NOT offer action when object already has ApplicationArea"
        );
    }

    #[test]
    fn application_area_action_not_offered_without_field_override() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    layout
    {
        area(content)
        {
            field(Name; Rec.Name)
            {
                Caption = 'Name';
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPageNoAA.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 8,
                character: 16,
            },
            end: super::super::Position {
                line: 8,
                character: 16,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let aa_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("applicationarea"))
            .collect();

        assert!(
            aa_actions.is_empty(),
            "Should NOT offer action when no field-level ApplicationArea"
        );
    }

    #[test]
    fn application_area_action_not_offered_on_table_objects() {
        let ws = Workspace::new();

        let al_code = r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[100])
        {
            ApplicationArea = All;
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyTableAA.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 12,
            },
            end: super::super::Position {
                line: 6,
                character: 12,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let aa_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("applicationarea"))
            .collect();

        assert!(
            aa_actions.is_empty(),
            "Should NOT offer action on table objects"
        );
    }
}
