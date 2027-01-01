//! The two arguments in Sales.Validate(Name, Name) bind to different
//! declarations even when the same token appears in several adjacent calls.
use super::find_position;
use al_test_harness::{apply_edits, definition_start, definition_uri, hover_content, LspClient};
use serde_json::json;
use std::fs;
use std::time::Duration;

#[path = "fields/arguments.rs"]
mod arguments;
#[path = "fields/chains.rs"]
mod chains;
#[path = "fields/containers.rs"]
mod containers;
#[path = "fields/deprecated.rs"]
mod deprecated;
#[path = "fields/extensions.rs"]
mod extensions;
#[path = "fields/hints.rs"]
mod hints;
#[path = "fields/target.rs"]
mod target;
#[path = "fields/variadic.rs"]
mod variadic;
#[path = "fields/visibility.rs"]
mod visibility;

const FILE: &str = "Edit.Codeunit.al";
const FIRST: &str = "First.Table.al";
const SECOND: &str = "Second.Table.al";
const SALES: &str = r#"table 50111 "First Ledger"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[100]) { }
        field(3; Blocked; Boolean) { }
        field(5; "Rate Format"; Option) { OptionMembers = Amount,"%","A::B","begin"; }
    }
    keys
    {
        key(PrimaryKey; "No.", Name) { Clustered = true; }
    }
    procedure GetStages(): array[2] of Boolean begin end;
    procedure GetGrid(): array[2,3] of Boolean begin end;
    procedure GetTags(): List of [Text] begin end;
    procedure UseStages(var Entries: array[2] of Boolean; Days: array[2,3] of Date; Labels: List of [Text]; Data: Dictionary of [Text, SecretText])
    begin
    end;
}
"#;

const PURCHASE: &str = r#"table 50112 "Second Ledger"
{
    fields
    {
        field(1; Name; Text[50]) { }
    }
}
"#;

const HELPER: &str = r#"codeunit 50113 "Ledger Helper"
{
    procedure Validate(Value: Text)
    begin
    end;
}
"#;

const EDIT: &str = r#"codeunit 50114 "Edit Entries"
{
    procedure UpdateEntries(Name: Text[50])
    var
        Sales: Record "First Ledger";
        Purch: Record "Second Ledger";
        Helper: Codeunit "Ledger Helper";
    begin
        /* 🧾 */ Sales.Validate(Name, Name);
        Purch.SetRange(Name, Name);
        Sales.SetCurrentKey("No.", Name);
        Sales.TestField(/* 🧾 */ "No.");
        Sales.SetFilter(Name, '%1', Purch.Name);
        Helper.Validate(Name);
    end;
}
"#;

fn manifest() -> serde_json::Value {
    let mut manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../editor-e2e/arguments/app.json")).unwrap();
    manifest["idRanges"][0]["to"] = json!(50199);
    manifest
}

async fn start(packaged: bool) -> (tempfile::TempDir, LspClient) {
    let project = tempfile::tempdir().unwrap();
    let mut manifest = manifest();
    if packaged {
        let id = "91ed944e-9841-4c0a-a823-87d08b949cba";
        let folder = project.path().join(".alpackages");
        fs::create_dir(&folder).unwrap();
        manifest["dependencies"] =
            json!([{"id":id,"name":"Ledgers","publisher":"Tests","version":"1.0.0.0"}]);
        let symbols = json!({"Tables":[{"Id":50111,"Name":"First Ledger","Fields":[
            {"Id":1,"Name":"No.","TypeDefinition":{"Name":"Code","Length":20}},
            {"Id":2,"Name":"Name","TypeDefinition":{"Name":"Text","Length":100}},
            {"Id":3,"Name":"Blocked","TypeDefinition":{"Name":"Boolean"}},
            {"Id":5,"Name":"Rate Format","TypeDefinition":{
                "Name":"Option","OptionMembers":["Amount","%","A::B","begin"]
            }}
        ],"Methods":[
            {"Name":"GetStages","ReturnTypeDefinition":{"Name":"Boolean","ArrayDimensions":[2]}},
            {"Name":"GetGrid","ReturnTypeDefinition":{"Name":"Boolean","ArrayDimensions":[2,3]}},
            {"Name":"GetTags","ReturnTypeDefinition":{"Name":"List","TypeArguments":[{"Name":"Text"}]}},
            {"Name":"UseStages","Parameters":[
                {"Name":"Entries","IsVar":true,"TypeDefinition":{"Name":"Boolean","ArrayDimensions":[2]}},
                {"Name":"Days","TypeDefinition":{"Name":"Date","ArrayDimensions":[2,3]}},
                {"Name":"Labels","TypeDefinition":{"Name":"List","TypeArguments":[{"Name":"Text"}]}},
                {"Name":"Data","TypeDefinition":{"Name":"Dictionary","TypeArguments":[
                    {"Name":"Text"},{"Name":"SecretText"}
                ]}}
            ]}
        ]}], "Pages":[{"Id":50115,"Name":"Ledger Card","Properties":[
            {"Name":"SourceTable","Value":"50111"}
        ]}], "Codeunits":[
            {"Id":50156,"Name":"First Ledger Reader","Properties":[{"Name":"TableNo","Value":"50111"}]},
            {"Id":50157,"Name":"Empty Ledger Task"}
        ]});
        let app = super::symbol_package::symbol_package_with_source(id, "Ledgers", symbols, &[]);
        fs::write(folder.join("Tests_Ledgers_1.0.0.0.app"), app).unwrap();
    } else {
        fs::write(project.path().join(FIRST), SALES).unwrap();
    }
    fs::write(project.path().join("app.json"), manifest.to_string()).unwrap();
    for (path, text) in [
        (SECOND, PURCHASE),
        ("Helper.Codeunit.al", HELPER),
        (FILE, EDIT),
    ] {
        fs::write(project.path().join(path), text).unwrap();
    }
    let mut client = LspClient::spawn_zed(project.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, EDIT).await;
    (project, client)
}

fn at(source: &str, marked: &str) -> (u32, u32) {
    let (before, after) = marked.split_once('|').unwrap();
    let (row, col) = find_position(source, &format!("{before}{after}"))
        .unwrap_or_else(|| panic!("missing {marked}"));
    (row, col + before.encode_utf16().count() as u32)
}

async fn check_target(
    client: &mut LspClient,
    source: &str,
    anchor: &str,
    file: &str,
    target: &str,
    hover: &str,
) {
    let (line, col) = at(source, anchor);
    let text = match file {
        FIRST => SALES,
        SECOND => PURCHASE,
        FILE => source,
        _ => unreachable!(),
    };
    let (row, start) = find_position(text, target).unwrap();
    let reply = client
        .definition(FILE, line, col + 1)
        .await
        .unwrap_or_else(|| panic!("no definition at {anchor}"));
    assert_eq!(
        definition_uri(&reply),
        Some(client.file_uri(file).as_str()),
        "{anchor} {reply}"
    );
    assert_eq!(
        definition_start(&reply),
        Some(&json!({"line":row,"character":start})),
        "{anchor} {reply}"
    );
    let contents = client
        .hover(FILE, line, col + 1)
        .await
        .unwrap_or_else(|| panic!("no hover at {anchor}"));
    assert!(
        hover_content(&contents).unwrap().contains(hover),
        "{anchor} {contents}"
    );
}

#[tokio::test]
async fn follow_field_arguments_while_changing_the_record_at_the_keyboard() {
    let (_project, mut client) = start(false).await;
    for (anchor, file, target, hover) in [
        (
            "Validate(|Name, Name);",
            FIRST,
            "Name; Text",
            "Name: Text[100]",
        ),
        ("Validate(Name, |Name)", FILE, "Name: Text", "parameter"),
        (
            "SetRange(|Name, Name)",
            SECOND,
            "Name; Text",
            "Name: Text[50]",
        ),
        (
            "SetCurrentKey(\"No.\", |Name)",
            FIRST,
            "Name; Text",
            "Name: Text[100]",
        ),
        ("Helper.Validate(|Name)", FILE, "Name: Text", "parameter"),
        (
            "SetCurrentKey(|\"No.\", Name",
            FIRST,
            "\"No.\"; Code",
            "Code[20]",
        ),
        (
            "TestField(/* 🧾 */ |\"No.\");",
            FIRST,
            "\"No.\"; Code",
            "Code[20]",
        ),
        (
            "SetFilter(|Name, '%1'",
            FIRST,
            "Name; Text",
            "Name: Text[100]",
        ),
    ] {
        check_target(&mut client, EDIT, anchor, file, target, hover).await;
    }
    let (line, col) = find_position(EDIT, "Sales.Validate").unwrap();
    client
        .change_range_no_wait(FILE, (line, col)..(line, col + 5), "Purch")
        .await;
    let changed = EDIT.replace("Sales.Validate", "Purch.Validate");
    check_target(
        &mut client,
        &changed,
        "Validate(|Name, Name);",
        SECOND,
        "Name; Text",
        "Name: Text[50]",
    )
    .await;
    client.close_file(FILE).await;
    client.open_file_no_wait(FILE, EDIT).await;
    check_target(
        &mut client,
        EDIT,
        "Validate(|Name, Name);",
        FIRST,
        "Name; Text",
        "Name: Text[100]",
    )
    .await;
    client.shutdown().await;
}

#[tokio::test]
async fn references_and_rename_keep_record_fields_and_values_separate() {
    let (_project, mut client) = start(false).await;
    for (anchor, caller, other, count) in [
        (
            "Validate(|Name, Name);",
            EDIT.replace("Validate(Name,", "Validate(Title,")
                .replace("Key(\"No.\", Name)", "Key(\"No.\", Title)")
                .replace("Filter(Name,", "Filter(Title,"),
            Some((FIRST, SALES)),
            5,
        ),
        (
            "SetRange(|Name, Name);",
            EDIT.replace("SetRange(Name,", "SetRange(Title,")
                .replace("Purch.Name", "Purch.Title"),
            Some((SECOND, PURCHASE)),
            3,
        ),
        (
            "|Name: Text",
            EDIT.replace("Name: Text", "Title: Text")
                .replace("Name, Name);", "Name, Title);")
                .replace("Helper.Validate(Name)", "Helper.Validate(Title)"),
            None,
            4,
        ),
    ] {
        let (row, col) = at(EDIT, anchor);
        let references = client.references(FILE, row, col + 1).await;
        assert_eq!(references.len(), count, "{anchor} {references:?}");
        let edit = client.rename(FILE, row, col + 1, "Title").await.unwrap();
        let changes = edit["documentChanges"].as_array().unwrap();
        assert_eq!(
            changes.len(),
            1 + usize::from(other.is_some()),
            "{anchor} {edit}"
        );
        let result = |file: &str, text: &str| {
            let change = changes
                .iter()
                .find(|change| change["textDocument"]["uri"] == client.file_uri(file))
                .unwrap();
            let edits = change["edits"].as_array().unwrap();
            for e in edits {
                assert!(
                    references
                        .iter()
                        .any(|r| r["uri"] == client.file_uri(file) && r["range"] == e["range"]),
                    "{file} {e} {references:?}"
                );
            }
            apply_edits(text, edits)
        };
        assert_eq!(result(FILE, EDIT), caller, "{anchor} {edit}");
        if let Some((file, text)) = other {
            assert_eq!(
                result(file, text),
                text.replace("Name", "Title"),
                "{anchor} {edit}"
            );
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn packaged_field_arguments_are_navigable_and_read_only() {
    let (_project, mut client) = start(true).await;
    let (row, col) = at(EDIT, "Sales.Validate(|Name, Name)");
    let target = client.definition(FILE, row, col + 1).await.unwrap();
    assert!(
        definition_uri(&target).is_some_and(|uri| uri.contains("Table_50111_First_Ledger")),
        "{target}"
    );
    let hover = client.hover(FILE, row, col + 1).await.unwrap();
    assert!(
        hover_content(&hover).unwrap().contains("Name: Text"),
        "{hover}"
    );
    let refs = client.references(FILE, row, col + 1).await;
    for site in [
        "Validate(|Name,",
        "SetCurrentKey(\"No.\", |Name)",
        "SetFilter(|Name,",
    ] {
        let (line, character) = at(EDIT, site);
        assert!(
            refs.iter().any(|r| r["uri"] == client.file_uri(FILE)
                && r["range"]["start"] == json!({"line":line,"character":character})),
            "{site} {refs:?}"
        );
    }
    assert_eq!(refs.len(), 3, "{refs:?}");
    assert!(client.prepare_rename(FILE, row, col + 1).await.is_none());
    assert!(client.rename(FILE, row, col + 1, "NewName").await.is_none());
    let (row, col) = at(EDIT, "Sales.Validate(Name, |Name)");
    assert!(client.prepare_rename(FILE, row, col + 1).await.is_some());
    client.shutdown().await;
}

#[tokio::test]
async fn nested_with_blocks_bind_each_field_before_the_parameter() {
    let (_project, mut client) = start(false).await;
    let nested = r#"codeunit 50114 "Edit Entries"
{
    procedure UpdateEntries(Name: Text[50])
    var
        Sales: Record "First Ledger";
        Purch: Record "Second Ledger";
    begin
        with Sales do begin
            SetRange(Name, Name);
            with Purch do
                Validate(Name, Name);
            TestField(Name);
        end;
        Message(Name);
    end;
}
"#;
    client.change_file_no_wait(FILE, nested).await;
    for (anchor, file, target, hover) in [
        (
            "SetRange(|Name, Name)",
            FIRST,
            "Name; Text",
            "Name: Text[100]",
        ),
        (
            "Validate(Name, |Name)",
            SECOND,
            "Name; Text",
            "Name: Text[50]",
        ),
        ("TestField(|Name)", FIRST, "Name; Text", "Name: Text[100]"),
        ("Message(|Name)", FILE, "Name: Text", "parameter"),
    ] {
        check_target(&mut client, nested, anchor, file, target, hover).await;
    }
    let (line, col) = at(nested, "Validate(|Name, Name)");
    let refs = client.references(FILE, line, col + 1).await;
    assert_eq!(refs.len(), 3, "{refs:?}");
    let result = client.rename(FILE, line, col + 1, "Title").await.unwrap();
    let changes = result["documentChanges"].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{result}");
    for (file, source, expected) in [
        (
            FILE,
            nested,
            nested.replace("Validate(Name, Name)", "Validate(Title, Title)"),
        ),
        (SECOND, PURCHASE, PURCHASE.replace("Name", "Title")),
    ] {
        let change = changes
            .iter()
            .find(|d| d["textDocument"]["uri"] == client.file_uri(file))
            .unwrap();
        assert_eq!(
            apply_edits(source, change["edits"].as_array().unwrap()),
            expected
        );
    }
    client.shutdown().await;
}

const CARD: &str = r#"page 50115 "Ledger Card"
{
    PageType = Card;
    SourceTable = "First Ledger";
    layout
    {
        area(Content)
        {
            field(LedgerName; Rec.Name)
            {
                ApplicationArea = All;
            }
        }
    }
    procedure RunTest(NewValue: Text[100])
    begin
        Message(Name);
    end;

    var
        Name: Text[50];
}
"#;

async fn check_page_name(client: &mut LspClient, source: &str, implicit: bool) {
    let (target, name, hover) = if implicit {
        (FIRST, "Name; Text", "Name: Text[100]")
    } else {
        (FILE, "Name: Text", "global variable")
    };
    check_target(client, source, "Message(|Name)", target, name, hover).await;
    check_target(
        client,
        source,
        "Rec.|Name)",
        FIRST,
        "Name; Text",
        "Name: Text[100]",
    )
    .await;
    let (line, column) = at(source, "Message(|Name)");
    let refs = client.references(FILE, line, column + 1).await;
    assert_eq!(refs.len(), if implicit { 4 } else { 2 }, "{refs:?}");
    let edit = client
        .rename(FILE, line, column + 1, "Title")
        .await
        .unwrap();
    let changes = edit["documentChanges"].as_array().unwrap();
    assert_eq!(changes.len(), if implicit { 2 } else { 1 }, "{edit}");
    let page = changes
        .iter()
        .find(|c| c["textDocument"]["uri"] == client.file_uri(FILE))
        .unwrap();
    let expected = source.replace("Message(Name)", "Message(Title)");
    let expected = if implicit {
        expected.replace("Rec.Name", "Rec.Title")
    } else {
        expected.replace("Name: Text", "Title: Text")
    };
    assert_eq!(
        apply_edits(source, page["edits"].as_array().unwrap()),
        expected
    );
}

#[tokio::test]
async fn manifest_and_pragma_switch_a_live_page_between_field_and_global() {
    let (project, mut client) = start(false).await;
    let app = project.path().join("app.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&app).unwrap()).unwrap();
    client.change_file_no_wait(FILE, CARD).await;
    check_page_name(&mut client, CARD, true).await;
    for explicit in [true, false] {
        manifest["features"] = if explicit {
            json!(["NoImplicitWith"])
        } else {
            json!([])
        };
        fs::write(&app, manifest.to_string()).unwrap();
        client.files_changed_on_disk(&[("app.json", 2)]).await;
        let (row, col) = at(CARD, "Message(|Name)");
        let expected = client.file_uri(if explicit { FILE } else { FIRST });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let reply = client.definition(FILE, row, col + 1).await;
                if reply.as_ref().and_then(definition_uri) == Some(expected.as_str()) {
                    break;
                }
                client.next_notification(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("saving only app.json should switch the unsaved page");
        check_page_name(&mut client, CARD, !explicit).await;
        let action = if explicit { "enable" } else { "disable" };
        let local = format!("#pragma implicitwith {action}\n{CARD}");
        client.change_file_no_wait(FILE, &local).await;
        check_page_name(&mut client, &local, explicit).await;
        client.change_file_no_wait(FILE, CARD).await;
        check_page_name(&mut client, CARD, !explicit).await;
    }
    assert_eq!(fs::read_to_string(project.path().join(FILE)).unwrap(), EDIT);
    client.shutdown().await;
}

#[tokio::test]
async fn the_page_control_and_its_source_keep_separate_names() {
    let (_project, mut client) = start(false).await;
    let source = CARD.replace(
        "field(LedgerName; Rec.Name)",
        "field(/* caption */ Name; Name)",
    );
    client.change_file_no_wait(FILE, &source).await;
    let (row, col) = at(&source, "caption */ |Name;");
    assert!(client.definition(FILE, row, col + 1).await.is_none());
    assert!(client.hover(FILE, row, col + 1).await.is_none());
    let refs = client.references(FILE, row, col + 1).await;
    assert_eq!(refs.len(), 1, "{refs:?}");
    check_target(
        &mut client,
        &source,
        "Name; |Name)",
        FIRST,
        "Name; Text",
        "Name: Text[100]",
    )
    .await;
    let (row, col) = at(&source, "Name; |Name)");
    let edit = client.rename(FILE, row, col + 1, "Title").await.unwrap();
    let page = edit["documentChanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["textDocument"]["uri"] == client.file_uri(FILE))
        .unwrap();
    assert_eq!(
        apply_edits(&source, page["edits"].as_array().unwrap()),
        source
            .replace("Name; Name)", "Name; Title)")
            .replace("Message(Name)", "Message(Title)")
    );
    client.shutdown().await;
}
