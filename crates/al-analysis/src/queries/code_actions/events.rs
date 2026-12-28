//! Convert event subscribers to identifier syntax.

use super::{single_edit_ws, CodeActionEntry, CodeActionKind, TextEdit};
use url::Url;

pub(super) fn source_action_convert_event_subscriber(
    uri: &Url,
    text: &str,
    procedure: tree_sitter::Node<'_>,
) -> Option<CodeActionEntry> {
    let event = crate::queries::tests::procedure_attributes(procedure)
        .into_iter()
        .find_map(|attr| al_syntax::event_subscriber_attribute(attr, text.as_bytes()))?
        .event?;
    // Navigation also accepts identifiers and normalises whitespace. Only
    // rewrite a complete literal whose exact value survives that decoding.
    let literal = text.get(event.range.start_byte..event.range.end_byte)?;
    if event.name.is_empty()
        || !literal.starts_with('\'')
        || literal != format!("'{}'", event.name.replace('\'', "''"))
    {
        return None;
    }
    let edit = TextEdit {
        range: al_syntax::ts_range_to_syntax(&event.range, text.as_bytes()).into(),
        new_text: super::quote_identifier_value(&event.name),
    };

    Some(CodeActionEntry {
        title: "Convert event name to identifier".to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: false,
    })
}

#[cfg(test)]
mod tests {
    use super::super::Range;
    use super::source_action_convert_event_subscriber;
    use crate::queries::code_actions::source_actions;
    use al_workspace::Workspace;
    use url::Url;

    fn open_doc(ws: &al_workspace::Workspace, uri: &url::Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    #[test]
    fn event_subscriber_string_to_identifier_offered() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Subscriber"
{
    [EventSubscriber(ObjectType::Table, Database::"Sales Header", 'OnBeforeInsertEvent', '', false, false)]
    procedure OnSalesHeaderInsert(var Rec: Record "Sales Header"; RunTrigger: Boolean)
    begin
    end;
}
"#;
        let uri = Url::parse("file:///test/EventSub.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 5,
            },
            end: super::super::Position {
                line: 2,
                character: 5,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let ev_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                a.title.to_lowercase().contains("event")
                    && a.title.to_lowercase().contains("identifier")
            })
            .collect();

        assert!(
            !ev_actions.is_empty(),
            "Should offer event subscriber conversion"
        );
        let edit = ev_actions[0].edit.as_ref().expect("has edit");
        let (_, edits) = &edit.changes[0];
        assert!(
            edits
                .iter()
                .any(|e| e.new_text.contains("OnBeforeInsertEvent") && !e.new_text.contains('\'')),
            "Should replace string literal with identifier"
        );
    }

    /// `str::to_lowercase` is not length-preserving: `ẞ` (U+1E9E, 3 bytes)
    /// folds to `ß` (2 bytes). Deriving `eventsubscriber(`'s offset from the
    /// lowercased line and then slicing the original shifts every later index.
    #[test]
    fn event_subscriber_conversion_survives_a_non_ascii_character_before_the_attribute() {
        let ws = Workspace::new();
        let al_code = "codeunit 50100 \"My Subscriber\"\n{\n    [Obsolete('ẞ replaced', '25.0')] [EventSubscriber(ObjectType::Table, Database::\"Sales Header\", 'OnBeforeInsertEvent', '', false, false)]\n    procedure OnSalesHeaderInsert(var Rec: Record \"Sales Header\"; RunTrigger: Boolean)\n    begin\n    end;\n}\n";
        let uri = Url::parse("file:///test/EventSubUnicode.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let action = source_actions(
            &ws,
            &uri,
            Range {
                start: super::super::Position {
                    line: 2,
                    character: 5,
                },
                end: super::super::Position {
                    line: 2,
                    character: 5,
                },
            },
        )
        .into_iter()
        .find(|a| a.title == "Convert event name to identifier")
        .expect("conversion should still be offered");

        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "event subscriber non-ascii attribute",
        );
        assert!(
            updated.contains("[Obsolete('ẞ replaced', '25.0')]"),
            "the earlier attribute must be untouched: {updated}"
        );
        assert!(
            updated.contains("Database::\"Sales Header\", OnBeforeInsertEvent, '', false, false)"),
            "only the quoted event name is replaced: {updated}"
        );
    }

    #[test]
    fn event_conversion_quotes_the_value_and_only_changes_complete_literals() {
        let uri = Url::parse("file:///test/Observer.al").unwrap();
        for (argument, expected) in [
            ("'OnPicked'", Some("OnPicked")),
            ("'On Year''s End'", Some("\"On Year's End\"")),
            ("'On before, \"Pick\"'", Some("\"On before, \"\"Pick\"\"\"")),
            ("'\"Ready\"'", Some("\"\"\"Ready\"\"\"")),
            ("'end'", Some("\"end\"")),
            ("'Ärligen'", Some("\"Ärligen\"")),
            ("'A::B'", Some("\"A::B\"")),
            ("'No. (LCY)'", Some("\"No. (LCY)\"")),
            ("' OnPicked '", None),
            ("'On' + 'Picked'", None),
            ("''", None),
            ("\"On Year's End\"", None),
        ] {
            let text = format!(
                "codeunit 50162 Observers\n{{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, /* 🍏 */ {argument}, '', false, false)]\n    local procedure Log()\n    begin\n    end;\n}}\n"
            );
            let tree = al_syntax::AlParser::parse_quick(&text).tree;
            let pos = super::super::Position {
                line: 3,
                character: 0,
            };
            let procedure = super::super::ActionCursor::at(&text, pos)
                .unwrap()
                .scope(&tree)
                .procedure
                .unwrap();
            let action = source_action_convert_event_subscriber(&uri, &text, procedure);
            assert_eq!(
                action.is_some(),
                expected.is_some(),
                "{argument}: {action:?}"
            );
            if let (Some(action), Some(expected)) = (action, expected) {
                let updated = super::super::test_support::assert_action_applies_cleanly(
                    &text, &action, argument,
                );
                assert_eq!(updated, text.replacen(argument, expected, 1));
            }
        }
    }

    #[test]
    fn event_subscriber_not_offered_when_already_identifier() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Subscriber"
{
    [EventSubscriber(ObjectType::Table, Database::"Sales Header", OnBeforeInsertEvent, '', false, false)]
    procedure OnSalesHeaderInsert(var Rec: Record "Sales Header"; RunTrigger: Boolean)
    begin
    end;
}
"#;
        let uri = Url::parse("file:///test/EventSub2.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 5,
            },
            end: super::super::Position {
                line: 2,
                character: 5,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let ev_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                a.title.to_lowercase().contains("event")
                    && a.title.to_lowercase().contains("identifier")
            })
            .collect();

        assert!(
            ev_actions.is_empty(),
            "Should NOT offer when already using identifier"
        );
    }
}
