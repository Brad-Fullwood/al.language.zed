//! Share the buffers and requests between ordinary editor tests and the
//! optional compiler checks, so both apply the same server edits.

use al_test_harness::{apply_edits, LspClient};
use serde_json::{json, Value};

pub const RENDER: &str = "Convert legacy layout properties to rendering section";
pub const AREA: &str = "Set ApplicationArea = All on object and remove redundant field overrides";
pub const CONVERT_PAIR: &str = "Convert 2 promoted actions to actionRef";
pub const CONVERT_RECEIVE: &str = "Convert 'Receive' to actionRef";

pub fn find_position(content: &str, needle: &str) -> Option<(u32, u32)> {
    for (line_idx, line) in content.lines().enumerate() {
        if let Some(col_idx) = line.find(needle) {
            return Some((
                line_idx as u32,
                line[..col_idx].encode_utf16().count() as u32,
            ));
        }
    }
    None
}

pub fn apply_action(
    actions: &[Value],
    title: &str,
    uri: &str,
    version: i32,
    original: &str,
) -> String {
    apply_documents(actions, title, &[(uri, Some(version), original)])
        .pop()
        .unwrap()
}

/// Match by URI rather than relying on the order of the change array.
/// A closed target must have a null version, even when it was open earlier.
pub fn apply_documents(
    actions: &[Value],
    title: &str,
    documents: &[(&str, Option<i32>, &str)],
) -> Vec<String> {
    let matches: Vec<_> = actions.iter().filter(|a| a["title"] == title).collect();
    let [action] = matches.as_slice() else {
        panic!("expected exactly one {title:?} in {actions:?}");
    };
    apply_workspace_edit(&action["edit"], documents)
}

pub fn apply_workspace_edit(edit: &Value, documents: &[(&str, Option<i32>, &str)]) -> Vec<String> {
    let changes = edit["documentChanges"].as_array().unwrap();
    assert_eq!(
        changes.len(),
        documents.len(),
        "unexpected document changes: {edit}"
    );
    documents
        .iter()
        .map(|(uri, version, original)| {
            let change = changes
                .iter()
                .find(|e| e["textDocument"]["uri"] == *uri)
                .unwrap_or_else(|| panic!("missing edits for {uri}: {edit}"));
            assert_eq!(
                change["textDocument"],
                json!({"uri":uri, "version":version})
            );
            let edits = change["edits"].as_array().unwrap();
            assert!(!edits.is_empty(), "{change}");
            apply_edits(original, edits)
        })
        .collect()
}

pub async fn refactors(
    client: &mut LspClient,
    uri: &str,
    source: &str,
    needle: &str,
) -> Vec<Value> {
    let (line, character) = find_position(source, needle).unwrap();
    let cursor = json!({"line": line, "character": character});
    let reply = client
        .raw_request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": cursor, "end": cursor },
                "context": { "diagnostics": [], "only": ["refactor"] }
            }),
        )
        .await
        .unwrap();
    match reply {
        Value::Array(actions) => actions,
        Value::Null => Vec::new(),
        other => panic!("invalid code action reply: {other}"),
    }
}

pub fn cards() -> String {
    r#"namespace Test;

page 50171 "First Card"
{
    PageType = Card;
    layout { area(Content) { group(General) { field(Notes; NotesValue) {
        ApplicationArea = All;
    } } } }
    var
        NotesValue: Text[100];
}

page 50172 "Other Card"
{
    PageType = Card;
    layout
    {
        area(Content)
        {
            group(General)
            {
                field(Name; NameValue) { Caption = '📦'; ApplicationArea = All; Editable = false; }
                field(Notes; NotesValue) { ApplicationArea = Basic; }
            }
        }
    }
    var
        NameValue: Text[50];
        NotesValue: Text[100];
}"#
    .replace('\n', "\r\n")
}

pub fn inventory() -> String {
    r#"namespace Test;
page 50173 "Inventory Card"
{
    PageType = Card;
    ApplicationArea = All;
    PromotedActionCategories = 'New,Post,Report,Warehouse';
    actions
    {
        area(Processing)
        {
            action("Post Shipment")
            {
                Caption = 'Post 📦'; Promoted = true; PromotedCategory = Process;
                trigger OnAction()
                begin
                    Message('Posted');
                end;
            }
            action(Ship)
            {
                Promoted = true;
                PromotedCategory = Category4;
                trigger OnAction()
                begin
                    Message('Shipped');
                end;
            }
        }
    }
}"#
    .replace('\n', "\r\n")
}

pub const STOCK: &str = r#"namespace Test;

pageextension 50174 "Inventory Extras" extends "Inventory Card"
{
    actions
    {
        addlast(Processing)
        {
            action(Receive)
            {
                ApplicationArea = All;
                Caption = 'Receive';
                Promoted = true;
                PromotedCategory = Process;
                trigger OnAction()
                begin
                    Message('Received');
                end;
            }
        }
    }
}
"#;

pub fn reports() -> String {
    r#"namespace Test;

using System.Utilities;

report 50175 "First Print"
{
    RDLCLayout = './First.rdlc';
    dataset { dataitem(N; Integer) { column(RowNo; Number) { } } }
}

report 50176 "Warehouse Print"
{
    Caption = 'Warehouse 📦'; DefaultLayout = Word; // chosen
    RDLCLayout = './Warehouse.rdlc';
    WordLayout =
        './Buyer''s copy.docx'; // keep
    ExcelLayout = './Warehouse.xlsx';

    dataset
    {
        dataitem(N; Integer)
        {
            column(RowNo; Number) { }
        }
    }
    requestpage
    {
        layout
        {
            area(Content)
            {
                group(Options)
                {
                    field(ShowAll; ShowAll) { ApplicationArea = All; }
                }
            }
        }
    }
    // Captions
    labels
    {
        StatusLabel = 'Ready';
    }
    trigger OnPreReport()
    begin
        ShowAll := true;
    end;

    var
        ShowAll: Boolean;
}"#
    .replace('\n', "\r\n")
}

pub const MOVE_TIP: &str = "Move ToolTip to table field 'Name; Entry'";
pub const TIP_PAGE: &str = "Lookup.Page.al";
pub const TIP_TABLE: &str = "Lookup.Table.al";
pub const TIP_DATA: &str = r#"table 50177 "Unrelated Entry"
{
    fields { field(1; "Name; Entry"; Text[100]) { } }
}
table 50178 "Lookup Entry"
{
    fields
    {
        field(1; "Name; Entry"; Text[100])
        {
            DataClassification = CustomerContent;
        }
    }
}
"#;
pub fn lookup_page() -> String {
    r#"page 50179 "Lookup Card"
{
    PageType = Card;
    SourceTable = "Lookup Entry";
    layout
    {
        area(Content)
        {
            group(General)
            {
                field("Display; Name"; Rec. /* source */ "Name; Entry")
                {
                    ApplicationArea = All;
                    Caption = '📦'; ToolTip = 'Specifies the buyer''s name.',
                        Comment = 'Buyer name'; ShowMandatory = true; // keep
                }
            }
        }
    }
}
"#
    .replace('\n', "\r\n")
}

const ORDER_FILE: &str = "Posting.Codeunit.al";

fn posting(value: &str, method: &str) -> String {
    format!(
        r#"codeunit 50110 Posting
{{
    procedure Verify({value}: Boolean)
    begin
        if {value} then
            if /* 📦 */ {method} /* net */ () = 10 then
                Message('Posted');
    end;

    local procedure {method}(): Integer
    begin
        exit(10);
    end;

    procedure Amount(): Integer
    begin
        exit({method}());
    end;
}}
"#
    )
}

pub fn same_name_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("app.json"),
        include_str!("../../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    std::fs::write(
        project.path().join(ORDER_FILE),
        posting("Allowed", "Allowed"),
    )
    .unwrap();
    project
}

/// Rename from a call next to a same-named parameter, then from the
/// parameter's use after reopening the saved file at version zero.
pub async fn rename_method_then_parameter(root: &std::path::Path) {
    let mut client = LspClient::spawn_zed(root, json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    let file = root.join(ORDER_FILE);
    let uri = client.file_uri(ORDER_FILE);
    for (needle, replacement, expected) in [
        (
            "Allowed /* net */",
            "NetAmount",
            posting("Allowed", "NetAmount"),
        ),
        ("Allowed then", "CanPost", posting("CanPost", "NetAmount")),
    ] {
        let text = std::fs::read_to_string(&file).unwrap();
        let version = client.open_file_no_wait(ORDER_FILE, &text).await;
        assert_eq!(version, 0);
        let (line, col) = find_position(&text, needle).unwrap();
        let edit = client
            .rename(ORDER_FILE, line, col + 1, replacement)
            .await
            .unwrap();
        let updated = apply_workspace_edit(&edit, &[(&uri, Some(version), &text)]);
        assert_eq!(updated, [expected]);
        let new_text = &updated[0];
        client.change_file_no_wait(ORDER_FILE, new_text).await;
        std::fs::write(&file, new_text).unwrap();
        client.notify_saved(ORDER_FILE).await;
        client.close_file(ORDER_FILE).await;
    }
    let saved = std::fs::read_to_string(&file).unwrap();
    client.open_file_no_wait(ORDER_FILE, &saved).await;
    let (line, col) = find_position(&saved, "NetAmount /* net */").unwrap();
    assert_eq!(client.references(ORDER_FILE, line, col + 1).await.len(), 3);
    let lenses = client.code_lens(ORDER_FILE).await;
    let (line, _) = find_position(&saved, "local procedure NetAmount").unwrap();
    assert!(lenses.iter().any(|l|l["range"]["start"]["line"]==line && l["command"]["title"]=="2 references"),"{lenses:?}");
    client.shutdown().await;
}
