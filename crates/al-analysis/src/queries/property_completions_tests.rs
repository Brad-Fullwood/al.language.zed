//! Completion at property value and property name positions.
//!
//! `<|>` in a fixture marks the cursor.

use url::Url;

use super::completions::{completions_native, CompletionEntry};
use super::Position;
use al_workspace::Workspace;

const CURSOR: &str = "<|>";

fn uri() -> Url {
    Url::parse("file:///test/src/Fixture.al").unwrap()
}

fn cursor_position(text: &str) -> (String, Position) {
    let offset = text.find(CURSOR).expect("fixture has a cursor marker");
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let character = before
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .encode_utf16()
        .count() as u32;
    (text.replacen(CURSOR, "", 1), Position { line, character })
}

fn complete_in(workspace: &Workspace, fixture: &str) -> Vec<CompletionEntry> {
    let (text, position) = cursor_position(fixture);
    workspace.documents.open(uri(), text).unwrap();
    completions_native(workspace, &uri(), position).unwrap()
}

fn complete(fixture: &str) -> Vec<CompletionEntry> {
    complete_in(&Workspace::new(), fixture)
}

fn labels(items: &[CompletionEntry]) -> Vec<String> {
    let mut labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
    labels.sort();
    labels
}

fn has(items: &[CompletionEntry], label: &str) -> bool {
    items
        .iter()
        .any(|item| item.label.eq_ignore_ascii_case(label))
}

/// Built-in functions that a property value or name never takes.
fn assert_no_globals(items: &[CompletionEntry], case: &str) {
    for global in ["ClearAll", "Commit", "ApplicationPath", "Message", "Error"] {
        assert!(
            !has(items, global),
            "{case}: offered the global {global} among {:?}",
            labels(items)
        );
    }
}

fn data_classification_values() -> Vec<String> {
    let mut values: Vec<String> = [
        "AccountData",
        "CustomerContent",
        "EndUserIdentifiableInformation",
        "EndUserPseudonymousIdentifiers",
        "OrganizationIdentifiableInformation",
        "SystemMetadata",
        "ToBeClassified",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();
    values.sort();
    values
}

fn workspace_with_objects() -> Workspace {
    let workspace = Workspace::new();
    let field = |id: i32, name: &str| al_symbols::FieldSymbol {
        id,
        name: name.to_string(),
        type_name: "Code[20]".to_string(),
        properties: Vec::new(),
    };
    workspace.symbols.add_entries_owned(vec![
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            fields: vec![field(1, "No."), field(2, "Name")],
            ..Default::default()
        },
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Page,
            id: 22,
            name: "Customer List".to_string(),
            ..Default::default()
        },
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Report,
            id: 101,
            name: "Customer Listing".to_string(),
            ..Default::default()
        },
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Codeunit,
            id: 80,
            name: "Sales-Post".to_string(),
            ..Default::default()
        },
    ]);
    workspace
}

#[test]
fn object_level_value_without_semicolon_offers_the_enum_values() {
    // The text from the bug report: lower case, no semicolon, a section below.
    let items = complete(
        "table 50101 \"Change Log\"\n{\n    Caption = 'Change Log';\n    dataclassification = <|>\n\n    fields\n    {\n        field(1; \"Entry No.\"; Integer)\n        {\n        }\n    }\n}\n",
    );
    assert_eq!(labels(&items), data_classification_values());
}

#[test]
fn field_level_value_offers_the_enum_values() {
    let items = complete(
        "table 50101 Log\n{\n    fields\n    {\n        field(1; \"Entry No.\"; Integer)\n        {\n            DataClassification = <|>\n        }\n    }\n}\n",
    );
    assert_eq!(labels(&items), data_classification_values());
}

#[test]
fn a_partial_value_before_the_semicolon_offers_the_enum_values() {
    let items = complete(
        "table 50101 Log\n{\n    fields\n    {\n        field(1; \"Entry No.\"; Integer)\n        {\n            DATACLASSIFICATION = Cus<|>;\n        }\n    }\n}\n",
    );
    assert_eq!(labels(&items), data_classification_values());
}

#[test]
fn a_boolean_property_offers_true_and_false() {
    let items = complete(
        "table 50101 Log\n{\n    fields\n    {\n        field(1; \"Entry No.\"; Integer)\n        {\n            Editable = <|>\n        }\n    }\n}\n",
    );
    assert_eq!(
        labels(&items),
        vec!["false".to_string(), "true".to_string()]
    );
}

#[test]
fn a_page_field_editable_expression_offers_booleans_and_no_built_in_functions() {
    let items = complete(
        "page 50101 \"Log Card\"\n{\n    layout\n    {\n        area(Content)\n        {\n            field(Name; Rec.Name)\n            {\n                Editable = <|>\n            }\n        }\n    }\n    var\n        CanEdit: Boolean;\n}\n",
    );
    assert!(
        has(&items, "true") && has(&items, "false"),
        "{:?}",
        labels(&items)
    );
    assert!(has(&items, "CanEdit"), "{:?}", labels(&items));
    assert_no_globals(&items, "page field Editable");
}

#[test]
fn boolean_expressions_use_only_the_current_pages_source_table() {
    let workspace = Workspace::new();
    let table = |id, name: &str, flag: &str| al_symbols::SymbolEntry {
        kind: al_symbols::ObjectKind::Table,
        id,
        name: name.into(),
        fields: vec![al_symbols::FieldSymbol {
            id: 1,
            name: flag.into(),
            type_name: "Boolean".into(),
            properties: vec![],
        }],
        ..Default::default()
    };
    workspace.symbols.add_entries_owned(vec![
        table(50100, "Old Log", "OldFlag"),
        table(50101, "New Log", "NewFlag"),
        al_symbols::SymbolEntry {
            namespace: "Demo".into(),
            ..table(50102, "NewLog", "NewFlag")
        },
        al_symbols::SymbolEntry {
            namespace: "Demo.Sub".into(),
            ..table(50103, "New.Log", "NewFlag")
        },
    ]);
    let old = "page 50104 OldPage {\nSourceTable = \"Old Log\";\n}\n";
    let field = "layout { area(Content) { field(Title; Rec.Title) { Editable = Ne<|>; } } }";
    let action = "actions { area(Processing) { action(Go) { Enabled = Ne<|>; } } }";
    let unfinished = format!("{old}page 50105 P {{\nSourceTable = \"New Log\";\nlayout {{ area(Content) {{ field(Title; Rec.Title) {{ Editable = Ne<|>");
    for fixture in [
        format!("{old}page 50105 P {{\nSourceTable = \"New Log\";\n{field} }}"),
        format!("page 50105 P {{ SourceTable = \"New Log\"; {action} }}"),
        format!("page 50105 P {{ /*\nSourceTable = \"Old Log\";\n*/ Caption = 'SourceTable = Old;';\nSourceTable = \"New Log\"; {field} }}"),
        unfinished.replace("= \"New Log\"", "= /* note */ \"New Log\""),
        unfinished.replace("= \"New Log\"", "= \"New Log\" /* note */"),
        unfinished.replace("\"New Log\"", "NewLog"),
        unfinished.clone(),
    ] {
        let items = complete_in(&workspace, &fixture);
        assert_eq!(labels(&items), ["NewFlag", "false", "true"], "{fixture}");
    }
    // A short-name lookup alone cannot distinguish the two NewLog tables.
    workspace
        .symbols
        .add_entries_owned(vec![al_symbols::SymbolEntry {
            namespace: "Other".into(),
            ..table(50106, "NewLog", "OtherFlag")
        }]);
    for name in [
        "Demo.NewLog",
        "/* before */ Demo.NewLog /* after */",
        "Demo.Sub.\"New.Log\"",
        "/* before */ Demo.Sub.\"New.Log\" /* after */",
    ] {
        let fixture = unfinished.replace("\"New Log\"", name);
        assert_eq!(
            labels(&complete_in(&workspace, &fixture)),
            ["NewFlag", "false", "true"],
            "{name}"
        );
    }
    let other = unfinished.replace("\"New Log\"", "Other.NewLog");
    assert_eq!(
        labels(&complete_in(&workspace, &other)),
        ["OtherFlag", "false", "true"]
    );
    for name in [
        "Missing.NewLog",
        "Demo..NewLog",
        "Demo.",
        "Demo.Sub.New.Log",
    ] {
        let fixture = unfinished.replace("\"New Log\"", name);
        assert_eq!(
            labels(&complete_in(&workspace, &fixture)),
            ["false", "true"],
            "{name}"
        );
    }
    let no_source = format!("{old}page 50105 P {{ {action} }}");
    assert_eq!(
        labels(&complete_in(&workspace, &no_source)),
        ["false", "true"]
    );
}

#[test]
fn added_fields_and_actions_use_their_own_property_tables() {
    let table = "tableextension 50101 Ext extends \"Base Log\" { fields { field(50100; \"New Field\"; Boolean) { Da<|> } } }";
    let layout = "pageextension 50101 Ext extends \"Log Card\" { layout { addlast(Content) { field(Flag; Rec.Flag) { Ed<|> } } } }";
    let action = "pageextension 50101 Ext extends \"Log Card\" { layout { modify(Flag) { Editable = false; } } actions { addlast(Processing) { action(Go) { Ru<|> } } } }";
    for (fixture, expected, excluded) in [
        (table, "DataClassification", "RunObject"),
        (layout, "Editable", "RunObject"),
        (action, "RunObject", "Editable"),
    ] {
        let items = complete(fixture);
        assert!(
            has(&items, expected) && !has(&items, excluded),
            "{fixture}: {:?}",
            labels(&items)
        );
        assert_no_globals(&items, fixture);
    }
    assert_eq!(
        labels(&complete(
            &table.replace("Da<|>", "DataClassification = Cus<|>;")
        )),
        data_classification_values()
    );
    assert_eq!(
        labels(&complete(&layout.replace("Ed<|>", "Editable = tr<|>;"))),
        ["false", "true"]
    );
    let quoted = complete_in(
        &workspace_with_objects(),
        &action.replace("Ru<|>", "RunObject = Page \"Cust<|>\";"),
    );
    assert_eq!(labels(&quoted), ["Customer List"]);
    assert_eq!(quoted[0].insert_text, None, "already quoted");
    for silent in ["Caption = 'RunObject = Pa<|>';", "/* Enabled = tr<|> */"] {
        assert!(complete(&action.replace("Ru<|>", silent)).is_empty());
    }
}

#[test]
fn an_enum_property_on_a_page_offers_its_values() {
    let items = complete("page 50101 \"Log Card\"\n{\n    PageType = <|>\n}\n");
    assert!(has(&items, "Card") && has(&items, "List") && has(&items, "RoleCenter"));
    assert_no_globals(&items, "PageType");
}

#[test]
fn a_page_reference_offers_only_pages() {
    let workspace = workspace_with_objects();
    let items = complete_in(
        &workspace,
        "table 50101 Log\n{\n    DrillDownPageId = <|>\n    fields\n    {\n    }\n}\n",
    );
    assert!(has(&items, "Customer List"), "{:?}", labels(&items));
    assert!(
        !has(&items, "Customer"),
        "a table was offered: {:?}",
        labels(&items)
    );
    assert!(!has(&items, "Customer Listing"), "a report was offered");
    assert_no_globals(&items, "DrillDownPageId");
}

#[test]
fn a_table_reference_offers_only_tables() {
    let workspace = workspace_with_objects();
    let items = complete_in(
        &workspace,
        "codeunit 50101 Poster\n{\n    TableNo = <|>\n}\n",
    );
    assert!(has(&items, "Customer"), "{:?}", labels(&items));
    assert!(!has(&items, "Customer List"));
    assert_no_globals(&items, "TableNo");
}

#[test]
fn run_object_offers_object_types_then_objects_of_that_type() {
    let workspace = workspace_with_objects();
    let action = |value: &str| {
        format!(
            "page 50101 \"Log Card\"\n{{\n    actions\n    {{\n        area(Processing)\n        {{\n            action(Open)\n            {{\n                RunObject = {value}<|>\n            }}\n        }}\n    }}\n}}\n"
        )
    };
    let items = complete_in(&workspace, &action(""));
    assert!(has(&items, "Page") && has(&items, "Report") && has(&items, "Codeunit"));
    assert_no_globals(&items, "RunObject");

    let items = complete_in(&workspace, &action("Page "));
    assert!(has(&items, "Customer List"), "{:?}", labels(&items));
    assert!(!has(&items, "Customer Listing"));
    assert_no_globals(&items, "RunObject = Page");
}

#[test]
fn an_action_image_offers_image_names() {
    let items = complete(
        "page 50101 \"Log Card\"\n{\n    actions\n    {\n        area(Processing)\n        {\n            action(Post)\n            {\n                Image = <|>\n            }\n        }\n    }\n}\n",
    );
    assert!(
        has(&items, "Post"),
        "{:?}",
        &labels(&items)[..labels(&items).len().min(20)]
    );
    // `Error` and `Message` are image names, so check other globals.
    assert!(!has(&items, "ClearAll") && !has(&items, "Commit"));
}

#[test]
fn a_field_list_offers_the_fields_of_the_data_item_table() {
    let workspace = workspace_with_objects();
    let items = complete_in(
        &workspace,
        "report 50101 \"Log Report\"\n{\n    dataset\n    {\n        dataitem(Cust; Customer)\n        {\n            RequestFilterFields = <|>\n        }\n    }\n}\n",
    );
    assert!(
        has(&items, "No.") && has(&items, "Name"),
        "{:?}",
        labels(&items)
    );
    assert_no_globals(&items, "RequestFilterFields");
}

#[test]
fn a_free_text_property_offers_no_globals() {
    for fixture in [
        "table 50101 Log\n{\n    Caption = <|>\n}\n",
        "table 50101 Log\n{\n    fields\n    {\n        field(1; A; Integer)\n        {\n            MaxValue = <|>\n        }\n    }\n}\n",
        "enum 50101 Kind\n{\n    value(0; First)\n    {\n        Caption = <|>\n    }\n}\n",
    ] {
        let items = complete(fixture);
        assert!(items.is_empty(), "{fixture}: {:?}", labels(&items));
    }
}

#[test]
fn a_property_name_position_offers_property_names_and_sections() {
    let items = complete("table 50101 Log\n{\n    Data<|>\n    fields\n    {\n    }\n}\n");
    assert!(has(&items, "DataClassification") && has(&items, "DrillDownPageId"));
    assert!(has(&items, "fields") && has(&items, "keys") && has(&items, "trigger"));
    assert_no_globals(&items, "table property name");

    let items = complete(
        "table 50101 Log\n{\n    fields\n    {\n        field(1; A; Integer)\n        {\n            <|>\n        }\n    }\n}\n",
    );
    assert!(has(&items, "DataClassification") && has(&items, "Editable"));
    assert!(
        !has(&items, "DrillDownPageId"),
        "a table property offered on a field"
    );
    assert_no_globals(&items, "field property name");
}

#[test]
fn an_analysis_view_offers_its_properties_and_no_globals() {
    const VIEW: &str = "page 50101 Entries\n{\n    analysisviews\n    {\n        analysisview(\"By Source\")\n        {\n            <|>\n        }\n    }\n}\n";
    let items = complete(VIEW);
    assert!(has(&items, "DefinitionFile"), "{:?}", labels(&items));
    assert_no_globals(&items, "analysis view property name");

    let items = complete(&VIEW.replace("<|>", "Caption = <|>"));
    assert!(items.is_empty(), "{:?}", labels(&items));

    let items = complete("page 50101 Entries\n{\n    <|>\n}\n");
    assert!(has(&items, "analysisviews"), "{:?}", labels(&items));
}

#[test]
fn a_permission_set_extension_offers_its_properties() {
    let items =
        complete("permissionsetextension 50101 BasicExt extends \"D365 BASIC\"\n{\n    <|>\n}\n");
    assert!(
        has(&items, "Permissions") && has(&items, "IncludedPermissionSets"),
        "{:?}",
        labels(&items)
    );
}

#[test]
fn an_object_reference_offers_objects_of_the_project() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/test/src/LogList.Page.al"),
        "page 50102 \"Log List\"\n{\n}\n".to_string(),
    );
    let items = complete_in(
        &workspace,
        "table 50101 Log\n{\n    DrillDownPageId = <|>\n}\n",
    );
    assert!(has(&items, "Log List"), "{:?}", labels(&items));
}

#[test]
fn a_value_in_an_unknown_block_offers_no_globals() {
    let items = complete(
        "page 50101 Entries\n{\n    futureblock(A)\n    {\n        Caption = <|>\n    }\n}\n",
    );
    assert_no_globals(&items, "value in an unknown block");
}

#[test]
fn an_extension_offers_only_the_properties_an_extension_may_change() {
    let items = complete(
        "tableextension 50101 LogExt extends Customer\n{\n    fields\n    {\n        modify(Name)\n        {\n            <|>\n        }\n    }\n}\n",
    );
    assert!(has(&items, "Caption"), "{:?}", labels(&items));
    assert!(!has(&items, "DataClassification"), "{:?}", labels(&items));
    assert_no_globals(&items, "modify property name");
}

#[test]
fn an_equals_sign_in_code_is_still_code() {
    let items = complete(
        "codeunit 50101 Poster\n{\n    trigger OnRun()\n    var\n        Count: Integer;\n    begin\n        if Count = <|>\n    end;\n}\n",
    );
    assert!(has(&items, "ClearAll"), "code lost its built-in functions");
}

#[test]
fn subtype_and_scope_positions_only_offer_the_requested_kind() {
    let workspace = workspace_with_objects();
    for (word, name) in [
        ("Record", "Customer"),
        ("Page", "Customer List"),
        ("TestPage", "Customer List"),
        ("Report", "Customer Listing"),
        ("TestRequestPage", "Customer Listing"),
        ("Codeunit", "Sales-Post"),
    ] {
        for code in [
            format!("codeunit 1 Demo {{ var C: {word} <|>; }}"),
            format!("codeunit 1 Demo {{ procedure P(C: {word} <|>) begin end; }}"),
        ] {
            assert_eq!(labels(&complete_in(&workspace, &code)), [name], "{code}");
        }
    }
    for (kind, expected) in [
        ("Database", "Customer"),
        ("Page", "Customer List"),
        ("Report", "Customer Listing"),
        ("Codeunit", "Sales-Post"),
    ] {
        let code =
            format!("codeunit 1 Demo {{ trigger OnRun() begin Message('%1', {kind}::<|>); end; }}");
        assert_eq!(labels(&complete_in(&workspace, &code)), [expected]);
    }
    for code in [
        "pageextension 50100 Extra extends <|>",
        "pageextension 50100 Extra extends \"Customer L<|>",
    ] {
        assert_eq!(labels(&complete_in(&workspace, code)), ["Customer List"]);
    }
}

#[test]
fn object_positions_offer_the_complete_kind_and_escape_the_inserted_name() {
    use al_symbols::{ObjectKind, SymbolEntry};
    let workspace = Workspace::new();
    let mut symbols: Vec<_> = (1..=90)
        .map(|id| SymbolEntry {
            kind: ObjectKind::Table,
            id,
            name: format!("A{id}"),
            ..Default::default()
        })
        .collect();
    for (kind, name) in [
        (ObjectKind::Table, "Vendor"),
        (ObjectKind::Table, "Test \"Doc\" Log"),
        (ObjectKind::Enum, "Fleet Type"),
        (ObjectKind::Interface, "Sender"),
        (ObjectKind::Query, "My Query"),
        (ObjectKind::XmlPort, "My Import"),
    ] {
        symbols.push(SymbolEntry {
            kind,
            id: 100,
            name: name.into(),
            ..Default::default()
        });
    }
    workspace.symbols.add_entries_owned(symbols);
    let tables = complete_in(&workspace, "codeunit 1 Demo { var T: Record <|> }");
    assert_eq!(tables.len(), 92);
    assert!(has(&tables, "Vendor"));
    assert_eq!(
        tables
            .iter()
            .find(|item| item.label.starts_with("Test "))
            .unwrap()
            .insert_text
            .as_deref(),
        Some("\"Test \"\"Doc\"\" Log\"")
    );
    for (kind, expected) in [
        ("Enum", "Fleet Type"),
        ("Interface", "Sender"),
        ("Query", "My Query"),
        ("XmlPort", "My Import"),
    ] {
        let code = format!("codeunit 1 Demo {{ var X: {kind} \"<|> }}");
        let items = complete_in(&workspace, &code);
        assert_eq!(labels(&items), [expected]);
        assert_eq!(items[0].insert_text, None, "already quoted");
    }
    assert_eq!(
        labels(&complete_in(&workspace, "codeunit 1 Demo implements <|>")),
        ["Sender"]
    );
}

#[test]
fn no_completion_in_literals_comments_or_new_names() {
    for code in [
        "table 50100 <|>",
        "table 50100 T { fields { field(1; <|>; Text[50]) { } } }",
        "codeunit 50100 Demo { procedure <|>() begin end; }",
        "codeunit 50100 Demo { var Val<|>: Text; }",
        "codeunit 50100 Demo { procedure Run(Value: Integer)\nvar\n    <|>\nbegin end; }",
        "codeunit 50100 Demo { procedure Run(var Dest<|>: Integer) begin end; }",
        "page 50100 Demo { protected var\n    First<|>: Integer; }",
        "codeunit 50100 Demo { var L: Label 'can''t <|>'; }",
        "codeunit 50100 Demo { trigger OnRun() begin Message('abc.<|>'); end; }",
        "codeunit 50100 Demo { trigger OnRun() begin // A <|>\nend; }",
        "codeunit 50100 Demo { trigger OnRun() begin /* A\nRec.<|> */ end; }",
        "page 50100 P { // Caption = <|>\n}",
        "table 50100 T { Caption = 'abc.<|>'; }",
    ] {
        let items = complete(code);
        assert!(items.is_empty(), "{code}: {} items", items.len());
    }
    let items =
        complete("codeunit 1 C { trigger OnRun() begin Message('it''s OK'); /* text */ <|> end; }");
    assert!(has(&items, "Message"));
    assert!(has(&items, "true") && has(&items, "false"));
}

#[test]
fn field_type_triggers_and_attributes_come_from_the_compiler() {
    let items = complete("table 50100 T { fields { field(1; Name; <|>) {} } }");
    assert!(has(&items, "Text") && has(&items, "Enum") && has(&items, "Code"));
    assert!(!has(&items, "Page"));
    assert_no_globals(&items, "field type");
    for (code, yes, no) in [
        (
            "codeunit 50100 Demo { trigger <|>",
            "OnRun",
            "OnInstallAppPerCompany",
        ),
        (
            "codeunit 50100 Demo { Subtype = Install; trigger <|>",
            "OnInstallAppPerCompany",
            "OnRun",
        ),
        ("table 50100 T { trigger OnIn<|>", "OnInsert", "OnRun"),
        (
            "table 50100 T { fields { field(1; A; Code[20]) { trigger <|>",
            "OnValidate",
            "OnInsert",
        ),
        (
            "page 50100 P { actions { area(Processing) { action(A) { trigger <|>",
            "OnAction",
            "OnValidate",
        ),
        (
            "pageextension 50100 X extends P { layout { modify(Name) { trigger <|>",
            "OnAfterValidate",
            "OnAction",
        ),
        ("codeunit 50100 Demo { [<|>]", "IntegrationEvent", "Test"),
        (
            "codeunit 50100 Demo { Subtype = Test; [<|>]",
            "Test",
            "OnRun",
        ),
        (
            "page 50100 P { [<|>]",
            "IntegrationEvent",
            "EventSubscriber",
        ),
    ] {
        let items = complete(code);
        assert!(
            has(&items, yes) && !has(&items, no),
            "{code}: {:?}",
            labels(&items)
        );
        assert_no_globals(&items, code);
    }
}

#[test]
fn declaration_types_follow_the_cursor_before_and_after_indexing() {
    for fixture in [
        "codeunit 1 C { var A: <|>",
        "codeunit 1 C { procedure P()\nvar\n A: <|>;",
        "codeunit 1 C { procedure P(A: <|>)",
        "codeunit 1 C { procedure P(A: Text; var B: <|>",
        "codeunit 1 C { procedure P(): <|>",
        "codeunit 1 C { procedure P() Result: <|>",
    ] {
        let (text, pos) = cursor_position(fixture);
        let startup =
            super::completions::completions_before_index(&Workspace::new(), &uri(), &text, pos)
                .unwrap()
                .unwrap();
        let items = complete(fixture);
        assert_eq!(labels(&startup), labels(&items), "{fixture}");
        for name in ["Integer", "Text", "Dictionary", "Record", "Array", "List"] {
            assert!(has(&items, name), "{fixture}: {name}");
        }
        for name in ["actionref", "views", "Joker", "None", "Message"] {
            assert!(!has(&items, name), "{fixture}: {name}");
        }
        assert_eq!(
            has(&items, "Label"),
            fixture.contains("var A") || fixture.contains("\nvar\n")
        );
    }
}

#[test]
fn declaration_types_filter_partial_and_nested_references() {
    for (suffix, expected) in [
        ("var \"🚀 Value\": iNtEGe<|>r;", "Integer"),
        ("procedure P(): dic<|>", "Dictionary"),
        ("var A: List o<|>", "of"),
        ("var A: List of [\n  Intege<|>]", "Integer"),
        ("var A: Dictionary of [Te<|>, Integer]", "Text"),
        ("var A: Dictionary of [Text, List of [Bo<|>]]", "Boolean"),
        ("var A: Dictionary of [Code[20], Dec<|>]", "Decimal"),
        ("var A: array[2, 3] o<|>", "of"),
        ("var A: array[2] of Dec<|>", "Decimal"),
        ("var A: Record \"Sales Header\" te<|>", "temporary"),
    ] {
        let fixture = format!("codeunit 1 C {{ {suffix}");
        assert_eq!(labels(&complete(&fixture)), [expected], "{fixture}");
    }
    let workspace = workspace_with_objects();
    let items = complete_in(
        &workspace,
        "codeunit 1 C { var A: array[2] of Record \"Cust<|>",
    );
    assert_eq!(labels(&items), ["Customer"]);
    assert_eq!(items[0].insert_text, None);
}

#[test]
fn declaration_types_leave_value_expressions_alone() {
    for body in [
        "case X of 1: ",
        "case X of Flag: ",
        "case X of Status::Open: ",
        "X := ",
    ] {
        let fixture = format!("codeunit 1 C {{ procedure P(X: Boolean) begin {body}<|>");
        let items = complete(&fixture);
        assert!(!has(&items, "Dictionary"), "{fixture}");
        assert!(has(&items, "true"), "{fixture}");
    }
}
