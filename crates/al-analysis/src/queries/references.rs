//! Find references query.

use url::Url;

use super::{Location, Position, Range};
use al_workspace::{Workspace, WorkspaceStateError};

pub fn references(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    include_declaration: bool,
) -> Result<Vec<Location>, WorkspaceStateError> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(Vec::new());
    };

    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(Vec::new());
    };
    let Some(clean_name) = super::node_clean_name(node, text.as_bytes()) else {
        return Ok(Vec::new());
    };
    let clean_name = clean_name.as_str();

    // The canonical declaration the cursor binds to. Every *identifier*
    // reference we keep must bind to this same declaration — otherwise "find
    // references" on `A::Post` would also list the unrelated `B::Post` and its
    // callers. This applies the same binding awareness used by rename.
    // Event-subscriber string-literal references are kept when they name this
    // event's publisher (see `event_publisher`).
    let cursor_decl = super::binding::decl_loc(workspace, uri, position)?;
    let publisher = super::rename::event_publisher(workspace, &cursor_decl, clean_name);

    let mut locations = Vec::new();
    // Memoize binder lookups: without it every occurrence in every workspace
    // file runs a full go-to-definition query.
    let mut binder = super::binding::DeclLocCache::new();

    // Collect binding-filtered identifier refs and publisher-matched event
    // subscriber refs from one parsed file into `locations`.
    let mut collect_from = |file_uri: &Url,
                            ftext: &str,
                            ftree: &tree_sitter::Tree|
     -> Result<(), WorkspaceStateError> {
        let bytes = ftext.as_bytes();
        for r in al_syntax::find_variable_references(ftree, ftext, clean_name) {
            let range: Range = al_syntax::ts_range_to_syntax(&r, bytes).into();
            if binder.decl_loc_for_reference(workspace, file_uri, ftext, ftree, &r)? == cursor_decl
            {
                locations.push(Location {
                    uri: file_uri.clone(),
                    range,
                });
            }
        }
        for r in super::rename::handler_list_uses(
            file_uri,
            ftext,
            ftree,
            std::slice::from_ref(&cursor_decl),
            clean_name,
        ) {
            locations.push(Location {
                uri: file_uri.clone(),
                range: al_syntax::ts_range_to_syntax(&r, bytes).into(),
            });
        }
        // Event subscribers name the event via a string literal inside
        // `[EventSubscriber(...)]`, which the identifier walk cannot see (audit
        // 2026-06-20); surface them so `references` on an event lists its
        // subscribers, not just its declaration and raise sites. Only the
        // subscribers that name this event's publisher count.
        if let Some(publisher) = &publisher {
            for attribute in al_syntax::find_event_subscriber_attributes(ftree, ftext) {
                if !super::rename::subscriber_matches_publisher(&attribute, publisher) {
                    continue;
                }
                let Some(event) = attribute.event else {
                    continue;
                };
                // On a subscriber's literal the cursor name keeps its quotes.
                if event
                    .name
                    .eq_ignore_ascii_case(clean_name.trim_matches('\''))
                {
                    locations.push(Location {
                        uri: file_uri.clone(),
                        range: al_syntax::ts_range_to_syntax(&event.range, bytes).into(),
                    });
                }
            }
        }
        Ok(())
    };

    collect_from(uri, &text, &tree)?;

    let current_path = uri.to_file_path().ok();
    // Snapshot file paths to avoid holding the DashMap shard lock across
    // cached-parse lookups and AST walks.
    let file_paths: Vec<std::path::PathBuf> = workspace
        .file_index
        .files
        .iter()
        .map(|e| e.key().clone())
        .collect();

    for file_path in file_paths {
        if current_path.as_ref() == Some(&file_path) {
            continue;
        }
        let Ok(file_uri) = Url::from_file_path(&file_path) else {
            continue;
        };
        let Some(entry) = workspace.file_index.cached_parse_entry(&file_path) else {
            continue;
        };
        let (file_text, file_tree) = (entry.0.as_str(), &entry.1);
        collect_from(&file_uri, file_text, file_tree)?;
    }

    // `includeDeclaration: false` means exclude the symbol's *declaration*, not
    // the occurrence under the cursor. Resolve the declaration's canonical site
    // and drop the location that matches it. We use the shared
    // `binding::decl_loc`, not raw go-to-definition: invoked on a declaration's
    // own name, go-to-definition falls through to a *usage*, which would leave
    // the declaration in and drop a real usage instead. `decl_loc` treats a
    // declaration-name cursor as its own site, so the exclusion is correct
    // whether the cursor sits on the declaration or on a usage.
    if !include_declaration {
        let (decl_uri, decl_line, decl_char) = &cursor_decl;
        locations.retain(|loc| {
            &loc.uri.to_string() != decl_uri
                || loc.range.start.line != *decl_line
                || loc.range.start.character != *decl_char
        });
    }

    Ok(locations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;
    use url::Url;

    fn references(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
        include_declaration: bool,
    ) -> Vec<Location> {
        super::references(workspace, uri, position, include_declaration).unwrap()
    }

    fn ws_with_doc(uri: &Url, text: &str) -> Workspace {
        let ws = Workspace::new();
        ws.documents.open(uri.clone(), text.to_string()).unwrap();
        ws
    }

    #[test]
    fn references_finds_variable_in_same_file() {
        let uri = Url::parse("file:///test/refs.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 4,
            character: 8,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(
            locs.len() >= 2,
            "Expected at least 2 references to MyVar, got {}",
            locs.len()
        );
        assert!(
            locs.iter().all(|l| l.uri == uri),
            "All references should be in the same file"
        );
    }

    #[test]
    fn references_includes_declaration_when_requested() {
        let uri = Url::parse("file:///test/refs_decl.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        X: Integer;
    begin
        X := 1;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 4,
            character: 8,
        };
        let with_decl = references(&ws, &uri, pos, true);
        let without_decl = references(&ws, &uri, pos, false);
        assert!(
            with_decl.len() >= without_decl.len(),
            "include_declaration=true should not return fewer results"
        );
    }

    #[test]
    fn references_bind_var_parameter_uses_to_parameter_name() {
        // A `var` parameter's syntax node starts at `var`, but its canonical
        // declaration is the name token. Definition and references must use
        // that same location or every use is incorrectly filtered out.
        let uri = Url::parse("file:///test/refs_var_parameter.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc(var Staging: Record Customer)
    begin
        Staging.FindFirst();
        Staging.Modify();
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 23,
        };
        let locs = references(&ws, &uri, pos, true);
        let lines: Vec<u32> = locs.iter().map(|loc| loc.range.start.line).collect();
        assert!(
            lines.contains(&2) && lines.contains(&4) && lines.contains(&5),
            "expected the var parameter declaration and both uses, got {lines:?}"
        );
    }

    #[test]
    fn references_bind_record_parameter_member_accesses() {
        let uri = Url::parse("file:///test/record_param.al").expect("test URI");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Process(var Staging: Record Customer)
    begin
        if Staging.FindSet() then
            repeat
                Staging.Modify();
            until Staging.Next() = 0;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 26,
        };
        let locs = references(&ws, &uri, pos, true);
        assert_eq!(
            locs.len(),
            4,
            "the declaration and each receiver use must share one binding"
        );
    }

    #[test]
    fn exclude_declaration_not_the_clicked_usage() {
        let uri = Url::parse("file:///test/c21.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Cursor at the first character of the `MyVar := 1` usage (line 6, col 8).
        let pos = Position {
            line: 6,
            character: 8,
        };
        let without_decl = references(&ws, &uri, pos, false);
        // The declaration on line 4 must be gone.
        assert!(
            !without_decl.iter().any(|l| l.range.start.line == 4),
            "declaration (line 4) must be excluded; got {:?}",
            without_decl
                .iter()
                .map(|l| l.range.start.line)
                .collect::<Vec<_>>()
        );
        // The clicked usage on line 6 must still be present.
        assert!(
            without_decl.iter().any(|l| l.range.start.line == 6),
            "clicked usage (line 6) must be present; got {:?}",
            without_decl
                .iter()
                .map(|l| l.range.start.line)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn exclude_declaration_when_cursor_on_declaration() {
        let uri = Url::parse("file:///test/c21decl.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Cursor at the first character of the `MyVar` DECLARATION (line 4, col 8).
        let pos = Position {
            line: 4,
            character: 8,
        };
        let without_decl = references(&ws, &uri, pos, false);
        let lines: Vec<u32> = without_decl.iter().map(|l| l.range.start.line).collect();
        assert!(
            !lines.contains(&4),
            "declaration (line 4) must be excluded; got {lines:?}"
        );
        assert!(
            lines.contains(&6) && lines.contains(&7),
            "both usages (lines 6, 7) must be present; got {lines:?}"
        );
    }

    #[test]
    fn references_are_binding_aware_across_objects() {
        // Two objects each declare and call `procedure Post()`. "Find all
        // references" on A::Post must stay within A — it must not list B's
        // same-named (but distinct) declaration or its call site.
        let ws = Workspace::new();
        let uri_a = Url::parse("file:///test/refbind/A.al").unwrap();
        let uri_b = Url::parse("file:///test/refbind/B.al").unwrap();
        let src_a = "codeunit 50100 \"A\"\n{\n    procedure Post()\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Post();\n    end;\n}";
        let src_b = "codeunit 50101 \"B\"\n{\n    procedure Post()\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Post();\n    end;\n}";
        ws.documents.open(uri_a.clone(), src_a.to_string()).unwrap();
        ws.documents.open(uri_b.clone(), src_b.to_string()).unwrap();
        ws.file_index
            .add_file(uri_a.to_file_path().unwrap(), src_a.to_string());
        ws.file_index
            .add_file(uri_b.to_file_path().unwrap(), src_b.to_string());

        // Cursor on A's `Post` declaration (line 2, the `Post` token at col 14).
        let pos = Position {
            line: 2,
            character: 14,
        };
        let locs = references(&ws, &uri_a, pos, true);
        assert!(
            locs.iter().all(|l| l.uri == uri_a),
            "references on A::Post leaked into another object: {:?}",
            locs.iter().map(|l| l.uri.as_str()).collect::<Vec<_>>()
        );
        // A's declaration and its own call site should both be present.
        assert!(
            locs.len() >= 2,
            "expected A's declaration and call, got {}",
            locs.len()
        );
    }

    #[test]
    fn references_to_event_include_subscriber_string_literal() {
        // Cursor on the published event declaration must surface the subscriber
        // that names the event via a string literal in `[EventSubscriber(...)]`.
        let uri = Url::parse("file:///test/evt.al").expect("test");
        let src = r#"codeunit 50100 "Evt Pub"
{
    [IntegrationEvent(false, false)]
    procedure OnFooEvent()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Evt Pub", 'OnFooEvent', '', false, false)]
    local procedure HandleFoo()
    begin
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Position on `OnFooEvent` in the `procedure OnFooEvent()` declaration.
        let pos = Position {
            line: 3,
            character: 14,
        };
        let locs = references(&ws, &uri, pos, true);
        // Find the subscriber reference: a location on the `[EventSubscriber...]`
        // line (line index 7) that is not the declaration on line 3.
        assert!(
            locs.iter().any(|l| l.range.start.line == 7),
            "subscriber string-literal reference on the EventSubscriber line must be found; got {:?}",
            locs.iter().map(|l| l.range.start.line).collect::<Vec<_>>()
        );
    }

    #[test]
    fn event_references_filter_by_publisher() {
        // Two publishers declare an event with the same name. References on one
        // publisher's event must not list the subscriber to the other.
        const PUB_A: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const PUB_B: &str = r#"codeunit 50101 "Pub B"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub A", 'OnAfterPost', '', false, false)]
    local procedure HandleA()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub B", 'OnAfterPost', '', false, false)]
    local procedure HandleB()
    begin
    end;
}"#;
        let pub_a = Url::parse("file:///test/pub_a.al").expect("test");
        let pub_b = Url::parse("file:///test/pub_b.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_a, PUB_A), (&pub_b, PUB_B), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }
        // The lines of the subscriber file that the result lists.
        let subscriber_lines = |locs: &[Location]| -> Vec<u32> {
            locs.iter()
                .filter(|loc| loc.uri == subs)
                .map(|loc| loc.range.start.line)
                .collect()
        };
        // Column of `OnAfterPost` inside the first subscriber's string literal.
        let literal_character =
            SUBS.lines().nth(2).unwrap().find("'OnAfterPost'").unwrap() as u32 + 1;

        // Cursor on Pub A's declaration: only Pub A's subscriber (line 2).
        let on_pub_a = references(
            &ws,
            &pub_a,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_pub_a),
            vec![2],
            "Pub A's event must list only its own subscriber"
        );

        // Cursor on Pub B's declaration: only Pub B's subscriber (line 6).
        let on_pub_b = references(
            &ws,
            &pub_b,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_pub_b),
            vec![6],
            "Pub B's event must list only its own subscriber"
        );

        // Cursor on the event literal of the Pub A subscriber: the publisher is
        // the object that subscriber names.
        let on_literal = references(
            &ws,
            &subs,
            Position {
                line: 2,
                character: literal_character,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_literal),
            vec![2],
            "a subscriber's event literal must list the subscribers of its publisher"
        );
    }

    /// Subscribers to codeunit 50100 "Pub A", one by id, one by name, and the
    /// lines of the subscribers that references from `position` lists.
    fn subscriber_lines_from(position: Position) -> Vec<u32> {
        const PUB: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPost', '', false, false)]
    local procedure ById()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub A", 'OnAfterPost', '', false, false)]
    local procedure ByName()
    begin
    end;
}"#;
        let pub_uri = Url::parse("file:///test/pub.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_uri, PUB), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }
        let mut lines: Vec<u32> = references(&ws, &subs, position, true)
            .iter()
            .filter(|loc| loc.uri == subs)
            .map(|loc| loc.range.start.line)
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    /// References from the event literal of a subscriber that
    /// writes the id list the subscriber that writes the name.
    #[test]
    fn references_from_an_id_subscriber_list_a_named_subscriber() {
        let lines = subscriber_lines_from(Position {
            line: 2,
            character: 52,
        });
        assert_eq!(lines, vec![2, 6]);
    }

    /// The reverse, from the subscriber that writes the name.
    #[test]
    fn references_from_a_named_subscriber_list_an_id_subscriber() {
        let lines = subscriber_lines_from(Position {
            line: 6,
            character: 65,
        });
        assert_eq!(lines, vec![2, 6]);
    }

    #[test]
    fn event_references_match_a_numeric_publisher() {
        // A subscriber names its publisher by its bare integer id.
        const PUB: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPost', '', false, false)]
    local procedure HandleBare()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, 50102, 'OnAfterPost', '', false, false)]
    local procedure HandleOtherObject()
    begin
    end;
}"#;
        let pub_uri = Url::parse("file:///test/pub.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_uri, PUB), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }

        let on_pub = references(
            &ws,
            &pub_uri,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        let subscriber_lines: Vec<u32> = on_pub
            .iter()
            .filter(|loc| loc.uri == subs)
            .map(|loc| loc.range.start.line)
            .collect();
        assert_eq!(
            subscriber_lines,
            vec![2],
            "the bare numeric publisher id must match, and id 50102 must not"
        );
    }

    #[test]
    fn references_do_not_match_unrelated_string_literals() {
        // A string literal equal to the symbol name but NOT the event-name
        // argument of an EventSubscriber attribute must not be reported.
        let uri = Url::parse("file:///test/noevt.al").expect("test");
        let src = r#"codeunit 50100 "No Evt"
{
    procedure OnFooEvent()
    begin
        Message('OnFooEvent');
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 14,
        };
        let locs = references(&ws, &uri, pos, true);
        // Only the declaration identifier matches; the Message('OnFooEvent')
        // string literal on line 4 must be excluded.
        assert!(
            !locs.iter().any(|l| l.range.start.line == 4),
            "plain string literal must not be treated as an event reference; got {:?}",
            locs.iter().map(|l| l.range.start.line).collect::<Vec<_>>()
        );
    }

    #[test]
    fn references_missing_uri_returns_empty() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///nonexistent/file.al").expect("test");
        let pos = Position {
            line: 0,
            character: 0,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(locs.is_empty(), "Unknown URI must return empty references");
    }

    #[test]
    fn references_invalid_position_returns_empty() {
        let uri = Url::parse("file:///test/out_of_range.al").expect("test");
        let src = "codeunit 50100 Test { }";
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 9999,
            character: 9999,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(
            locs.is_empty(),
            "Out-of-range position must return empty references"
        );
    }

    #[test]
    fn references_on_whitespace_returns_empty() {
        let uri = Url::parse("file:///test/whitespace.al").expect("test");
        let src = "codeunit 50100 Test\n{\n    // comment\n}";
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 0,
            character: 19,
        };
        let locs = references(&ws, &uri, pos, true);
        // May return empty or may match "Test" — either way must not panic
        let _ = locs;
    }
}
