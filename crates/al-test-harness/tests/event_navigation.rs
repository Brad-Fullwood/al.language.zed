//! Follow the commands returned to Zed, including the editor's actual
//! window/showDocument request. A correct title can hide a wrong destination.

use al_test_harness::LspClient;
use serde_json::{json, Value};
use std::fs;

const UNIT: &str = "Orchard.Codeunit.al";
const TABLE: &str = "Orchard.Table.al";
const HANDLERS: &str = "Subscriber #1 Été.Codeunit.al";
const UNIT_TEXT: &str = r#"codeunit 50101 Orchard
{
    [IntegrationEvent(false, false)]
    procedure OnPicked()
    begin
    end;

    [IntegrationEvent(false, false)]
    procedure OnPacked()
    begin
    end;
}"#;
const TABLE_TEXT: &str = r#"table 50102 Orchard
{
    fields
    {
        field(1; Id; Integer) { }
    }

    [IntegrationEvent(false, false)]
    procedure OnPicked()
    begin
    end;
}"#;
const HANDLERS_TEXT: &str = r#"codeunit 50103 "Fruit Logs"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Orchard, 'OnPicked', '', false, false)]
    /*🍏 été*/ local procedure "Log Pêches"()
    begin
    end;

    [EventSubscriber(ObjectType::Table, Database::Orchard, 'OnPicked', '', false, false)]
    local procedure LogTablePick()
    begin
    end;
}"#;

async fn project() -> (tempfile::TempDir, LspClient) {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in [
        ("app.json", include_str!("../data/test_al_project/app.json")),
        (UNIT, UNIT_TEXT),
        (TABLE, TABLE_TEXT),
        (HANDLERS, HANDLERS_TEXT),
    ] {
        fs::write(dir.path().join(name), content).unwrap();
    }
    let client = LspClient::spawn_zed(dir.path(), json!({"enableCodeAnalysis": false}))
        .await
        .unwrap();
    (dir, client)
}

#[derive(Clone, Copy, Debug)]
struct Site(&'static str, u32, u32, u32);

// Expected LSP ranges on the five names. These stay put when an
// attribute on the line above is changed, saved or discarded.
const PICKED: Site = Site(UNIT, 3, 14, 22);
const PACKED: Site = Site(UNIT, 8, 14, 22);
const TABLE_PICKED: Site = Site(TABLE, 8, 14, 22);
const LOG_UNIT: Site = Site(HANDLERS, 3, 31, 43);
const LOG_TABLE: Site = Site(HANDLERS, 8, 20, 32);

impl Site {
    fn range(self) -> Value {
        let Self(_, line, start, end) = self;
        json!({"start": {"line": line, "character": start}, "end": {"line": line, "character": end}})
    }

    async fn command(self, client: &mut LspClient, title: &str) -> Value {
        let lenses = client.code_lens(self.0).await;
        let lens = lenses
            .iter()
            .find(|lens| lens["range"] == self.range() && lens["command"]["title"] == title)
            .unwrap_or_else(|| panic!("{self:?} missing {title}: {lenses:?}"));
        lens["command"].clone()
    }

    async fn follow(self, client: &mut LspClient, title: &str, to: Self) {
        let command = self.command(client, title).await;
        self.execute(client, command, to).await;
    }

    async fn execute(self, client: &mut LspClient, command: Value, to: Self) {
        let action = if self.0 == HANDLERS {
            "al.showEventSource"
        } else {
            "al.showSubscribers"
        };
        self.execute_action(client, command, action, to).await;
    }

    async fn follow_reference(self, client: &mut LspClient, to: Self) {
        let command = self.command(client, "1 reference").await;
        self.execute_action(client, command, "al.findReferences", to)
            .await;
    }

    async fn execute_action(self, client: &mut LspClient, command: Value, action: &str, to: Self) {
        assert_eq!(command["command"], action);
        client.drain_notifications();
        let locations = client
            .execute_command_answering_requests(action, command["arguments"].clone())
            .await
            .unwrap();
        let uri = client.file_uri(to.0);
        let expected = to.range();
        assert_eq!(locations, json!([{"uri": uri, "range": expected}]));
        let shown: Vec<_> = client
            .drain_notifications()
            .into_iter()
            .filter(|(method, _)| method == "window/showDocument")
            .map(|(_, params)| params)
            .collect();
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0]["uri"], uri);
        assert_eq!(shown[0]["selection"], expected);
        assert_eq!(shown[0]["takeFocus"], true);
    }
}

const CONVERT: &str = "Convert event name to identifier";

async fn converted(client: &mut LspClient, original: &str, line: u32) -> String {
    let actions = client.code_actions(HANDLERS, line, line).await;
    let matches: Vec<_> = actions.iter().filter(|a| a["title"] == CONVERT).collect();
    let [action] = matches.as_slice() else {
        panic!("expected one conversion on line {line}: {actions:?}");
    };
    let changes = action["edit"]["documentChanges"].as_array().unwrap();
    let [change] = changes.as_slice() else {
        panic!("expected one subscriber edit: {action}");
    };
    assert_eq!(
        change["textDocument"],
        json!({"uri": client.file_uri(HANDLERS), "version": 0})
    );
    al_test_harness::apply_edits(original, change["edits"].as_array().unwrap())
}

#[tokio::test]
async fn convert_a_quoted_event_then_follow_the_same_publisher() {
    let (_dir, mut client) = project().await;
    let publisher = UNIT_TEXT.replace("OnPicked", "\"On Year's End\"");
    let text = HANDLERS_TEXT.replacen("'OnPicked'", "'On Year''s End'", 1);
    client.open_file_no_wait(UNIT, &publisher).await;
    client.open_file_no_wait(HANDLERS, &text).await;
    let updated = converted(&mut client, &text, 2).await;
    assert_eq!(
        updated,
        text.replace("'On Year''s End'", "\"On Year's End\"")
    );
    client.change_file_no_wait(HANDLERS, &updated).await;
    let again = client.code_actions(HANDLERS, 2, 2).await;
    assert!(!again.iter().any(|a| a["title"] == CONVERT));
    let picked = Site(UNIT, 3, 14, 29);
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".On Year's End"#,
            picked,
        )
        .await;
    picked.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    client.shutdown().await;
}

#[tokio::test]
async fn convert_a_multiline_subscriber_from_either_the_literal_or_the_procedure() {
    let (_dir, mut client) = project().await;
    let text = HANDLERS_TEXT.replacen(
        "ObjectType::Codeunit, Codeunit::Orchard, 'OnPicked', '', false, false",
        "\n        ObjectType::Codeunit,\n        Codeunit::Orchard,\n        /*🍏, été*/ 'OnPicked',\n        '',\n        false,\n        false",
        1,
    ).replace('\n', "\r\n");
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    client.open_file_no_wait(HANDLERS, &text).await;
    let expected = text.replacen("'OnPicked'", "OnPicked", 1);
    for line in [5, 9] {
        assert_eq!(converted(&mut client, &text, line).await, expected);
    }
    client.change_file_no_wait(HANDLERS, &expected).await;
    PICKED
        .follow(&mut client, "1 subscriber", Site(HANDLERS, 9, 31, 43))
        .await;
    client.shutdown().await;
}

#[tokio::test]
async fn a_neighbouring_subscriber_is_not_an_edit_target() {
    let (_dir, mut client) = project().await;
    let text = HANDLERS_TEXT.replacen(
        "    [EventSubscriber",
        "    local procedure Unrelated()\n    begin\n    end;\n    [EventSubscriber",
        1,
    );
    client.open_file_no_wait(HANDLERS, &text).await;
    let actions = client.code_actions(HANDLERS, 4, 4).await;
    assert!(
        !actions.iter().any(|a| a["title"] == CONVERT),
        "{actions:?}"
    );
    assert_eq!(
        converted(&mut client, &text, 5).await,
        text.replacen("'OnPicked'", "OnPicked", 1)
    );
    client.shutdown().await;
}

#[tokio::test]
async fn comments_in_attributes_leave_links_and_literal_selections_intact() {
    let (_dir, mut client) = project().await;
    let commented = HANDLERS_TEXT
        .replace("Codeunit::Orchard", "/* source, type */ Codeunit::Orchard")
        .replace("'OnPicked'", "/* hook */ 'OnPicked'");
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    client.open_file_no_wait(TABLE, TABLE_TEXT).await;
    client.open_file_no_wait(HANDLERS, &commented).await;
    PICKED
        .follow_reference(&mut client, Site(HANDLERS, 2, 92, 102))
        .await;
    TABLE_PICKED
        .follow_reference(&mut client, Site(HANDLERS, 7, 70, 80))
        .await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    TABLE_PICKED
        .follow(&mut client, "1 subscriber", LOG_TABLE)
        .await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPicked"#,
            PICKED,
        )
        .await;
    LOG_TABLE
        .follow(
            &mut client,
            r#"Handles Table "Orchard".OnPicked"#,
            TABLE_PICKED,
        )
        .await;
    client.shutdown().await;
}

#[tokio::test]
async fn qualified_subscribers_select_the_final_name_and_follow_its_event() {
    let (_dir, mut client) = project().await;
    let namespaced = format!("namespace Food.Produce;\n{UNIT_TEXT}");
    let qualified = HANDLERS_TEXT.replace("Codeunit::Orchard", "Codeunit::Food.Produce.Orchard");
    client.open_file_no_wait(UNIT, &namespaced).await;
    client.open_file_no_wait(HANDLERS, &qualified).await;
    let publisher = Site(UNIT, 4, 14, 22);
    publisher
        .follow(&mut client, "1 subscriber", LOG_UNIT)
        .await;
    publisher
        .follow_reference(&mut client, Site(HANDLERS, 2, 75, 85))
        .await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPicked"#,
            publisher,
        )
        .await;
    client.shutdown().await;
}

#[tokio::test]
async fn a_quoted_numeric_name_and_a_bare_id_target_different_publishers() {
    const ALT: &str = "Alternative.Codeunit.al";
    const OTHER: Site = Site(ALT, 3, 14, 22);
    let (_dir, mut client) = project().await;
    let named = UNIT_TEXT.replace("Orchard", r#""50104""#);
    let other = UNIT_TEXT.replace("50101 Orchard", "50104 Alternative");
    let quoted = HANDLERS_TEXT.replace("Codeunit::Orchard", r#"Codeunit::"50104""#);
    client.open_file_no_wait(UNIT, &named).await;
    client.open_file_no_wait(ALT, &other).await;
    client.open_file_no_wait(HANDLERS, &quoted).await;
    PICKED
        .follow_reference(&mut client, Site(HANDLERS, 2, 62, 72))
        .await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    OTHER.command(&mut client, "0 references").await;
    OTHER.command(&mut client, "0 subscribers").await;
    LOG_UNIT
        .follow(&mut client, r#"Handles Codeunit "50104".OnPicked"#, PICKED)
        .await;

    let bare = HANDLERS_TEXT.replace("Codeunit::Orchard", "50104");
    client.change_file_no_wait(HANDLERS, &bare).await;
    PICKED.command(&mut client, "0 subscribers").await;
    PICKED.command(&mut client, "0 references").await;
    OTHER
        .follow_reference(&mut client, Site(HANDLERS, 2, 50, 60))
        .await;
    OTHER.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Alternative".OnPicked"#,
            OTHER,
        )
        .await;

    // An unmapped id must never fall back to an object with that name.
    client
        .change_file_no_wait(ALT, &other.replace("50104", "50105"))
        .await;
    PICKED.command(&mut client, "0 subscribers").await;
    PICKED.command(&mut client, "0 references").await;
    client.shutdown().await;
}

#[tokio::test]
async fn following_an_already_resolved_lens_survives_closing_the_source_buffer() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    client.open_file_no_wait(HANDLERS, HANDLERS_TEXT).await;
    let subscribers = PICKED.command(&mut client, "1 subscriber").await;
    let publisher = LOG_UNIT
        .command(&mut client, r#"Handles Codeunit "Orchard".OnPicked"#)
        .await;
    client.close_file(UNIT).await;
    client.close_file(HANDLERS).await;
    PICKED.execute(&mut client, subscribers, LOG_UNIT).await;
    LOG_UNIT.execute(&mut client, publisher, PICKED).await;
    client.shutdown().await;
}

#[tokio::test]
async fn same_named_publishers_link_only_to_their_own_subscriber() {
    let (_dir, mut client) = project().await;
    // Subscribers are indexed even when their file has never been opened.
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    client.open_file_no_wait(TABLE, TABLE_TEXT).await;
    TABLE_PICKED
        .follow(&mut client, "1 subscriber", LOG_TABLE)
        .await;
    client.shutdown().await;
}

#[tokio::test]
async fn event_references_disappear_while_the_publisher_is_ambiguous_and_return_on_undo() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    client.open_file_no_wait(HANDLERS, HANDLERS_TEXT).await;
    // The table publishes OnPicked too. Its subscriber must never be a
    // fallback while the codeunit selector or the event is being edited.
    let overloaded = UNIT_TEXT.replace(
        "    procedure OnPacked()",
        "    procedure OnPicked(Count: Integer)",
    );
    let subscriber_uri = client.file_uri(HANDLERS);
    let publisher = json!({"uri": client.file_uri(UNIT), "range": PICKED.range()});
    for (selector, owner, bound) in [
        ("Codeunit::Orchard", UNIT_TEXT, true),
        ("Codeunit::Missing.Orchard", UNIT_TEXT, false),
        ("Page::Orchard", UNIT_TEXT, false),
        ("Codeunit::Orchard", overloaded.as_str(), false),
        ("Codeunit::Orchard", UNIT_TEXT, true),
    ] {
        let handlers = HANDLERS_TEXT.replace("Codeunit::Orchard", selector);
        client.change_file_no_wait(UNIT, owner).await;
        client.change_file_no_wait(HANDLERS, &handlers).await;
        let line = handlers.lines().nth(2).unwrap();
        let (prefix, _) = line.split_once("'OnPicked'").unwrap();
        let start = prefix.encode_utf16().count() as u32;
        let literal = Site(HANDLERS, 2, start, start + 10);
        let hit = json!({"uri": subscriber_uri, "range": literal.range()});
        let target = client.definition(HANDLERS, 2, start + 1).await;
        assert_eq!(target.is_some(), bound, "{selector}: {target:?}");
        if let Some(links) = target {
            assert_eq!(links.as_array().unwrap().len(), 1, "{selector}: {links}");
            assert_eq!(links[0]["targetUri"], publisher["uri"]);
            assert_eq!(links[0]["targetSelectionRange"], publisher["range"]);
        }
        for include in [false, true] {
            let refs = client
                .raw_request(
                    "textDocument/references",
                    json!({
                        "textDocument": {"uri": subscriber_uri},
                        "position": {"line": 2, "character": start + 1},
                        "context": {"includeDeclaration": include},
                    }),
                )
                .await
                .unwrap();
            if !bound {
                assert_eq!(
                    refs,
                    Value::Null,
                    "{selector}, includeDeclaration={include}"
                );
            } else if include {
                let sites = refs.as_array().unwrap();
                assert_eq!(sites.len(), 2, "{sites:?}");
                assert!(
                    sites.contains(&publisher) && sites.contains(&hit),
                    "{sites:?}"
                );
            } else {
                assert_eq!(refs, json!([hit]));
            }
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn handler_links_select_the_named_event_in_the_correct_object_kind() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(HANDLERS, HANDLERS_TEXT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPicked"#,
            PICKED,
        )
        .await;
    LOG_TABLE
        .follow(
            &mut client,
            r#"Handles Table "Orchard".OnPicked"#,
            TABLE_PICKED,
        )
        .await;
    client.shutdown().await;
}

#[tokio::test]
async fn subscriber_move_and_discard_refresh_both_directions() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    client.open_file_no_wait(HANDLERS, HANDLERS_TEXT).await;
    let moved = format!(
        "// Unsaved change\n{}",
        HANDLERS_TEXT.replacen("'OnPicked'", "'OnPacked'", 1)
    );
    let moved_handler = Site(HANDLERS, 4, 31, 43);
    client.change_file_no_wait(HANDLERS, &moved).await;
    PICKED.command(&mut client, "0 subscribers").await;
    PACKED
        .follow(&mut client, "1 subscriber", moved_handler)
        .await;
    moved_handler
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPacked"#,
            PACKED,
        )
        .await;
    client.close_file(HANDLERS).await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    PACKED.command(&mut client, "0 subscribers").await;
    client.shutdown().await;
}

#[tokio::test]
async fn numeric_subscriptions_are_references_and_navigate_by_object_id() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    let numeric = HANDLERS_TEXT
        .replace("Codeunit::Orchard", "50101")
        .replace("Database::Orchard", "50102");
    client.open_file_no_wait(HANDLERS, &numeric).await;
    PICKED.command(&mut client, "1 reference").await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPicked"#,
            PICKED,
        )
        .await;
    LOG_TABLE
        .follow(
            &mut client,
            r#"Handles Table "Orchard".OnPicked"#,
            TABLE_PICKED,
        )
        .await;

    // The subscriber text hasn't changed. A numeric target still follows
    // its object's new name, but stops matching if its ID is reassigned.
    let renamed = UNIT_TEXT.replace("Orchard", "FruitFarm");
    client.change_file_no_wait(UNIT, &renamed).await;
    PICKED.command(&mut client, "1 reference").await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "FruitFarm".OnPicked"#,
            PICKED,
        )
        .await;
    client
        .change_file_no_wait(UNIT, &renamed.replace("50101", "50104"))
        .await;
    PICKED.command(&mut client, "0 references").await;
    PICKED.command(&mut client, "0 subscribers").await;
    client.shutdown().await;
}

#[tokio::test]
async fn internal_event_rename_updates_the_handler_and_leaves_the_other_object_alone() {
    let (_dir, mut client) = project().await;
    client.open_file_no_wait(UNIT, UNIT_TEXT).await;
    let handlers = HANDLERS_TEXT.replace("Codeunit::Orchard", "50101");
    client.open_file_no_wait(HANDLERS, &handlers).await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    let internal = UNIT_TEXT.replacen("IntegrationEvent(false, false)", "InternalEvent(false)", 1);
    client.change_file_no_wait(UNIT, &internal).await;
    PICKED.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnPicked"#,
            PICKED,
        )
        .await;

    let edit = client
        .rename(UNIT, PICKED.1, PICKED.2 + 1, "OnHarvest")
        .await
        .unwrap();
    let changes = edit["documentChanges"].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{edit}");
    for (file, text) in [(UNIT, internal.as_str()), (HANDLERS, handlers.as_str())] {
        let uri = client.file_uri(file);
        let change = changes
            .iter()
            .find(|ch| ch["textDocument"]["uri"] == uri)
            .unwrap_or_else(|| panic!("no edits to {file}: {edit}"));
        let updated = al_test_harness::apply_edits(text, change["edits"].as_array().unwrap());
        assert_eq!(updated, text.replacen("OnPicked", "OnHarvest", 1), "{file}");
        client.change_file_no_wait(file, &updated).await;
    }
    let harvest = Site(UNIT, PICKED.1, PICKED.2, PICKED.2 + 9);
    harvest.follow(&mut client, "1 subscriber", LOG_UNIT).await;
    LOG_UNIT
        .follow(
            &mut client,
            r#"Handles Codeunit "Orchard".OnHarvest"#,
            harvest,
        )
        .await;
    LOG_TABLE
        .follow(
            &mut client,
            r#"Handles Table "Orchard".OnPicked"#,
            TABLE_PICKED,
        )
        .await;
    client.shutdown().await;
}
