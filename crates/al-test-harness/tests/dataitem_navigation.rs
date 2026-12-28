//! Dataset columns and page controls can have the same name as their source.
//! A field edit must leave the exported names and control names intact.

use al_test_harness::*;
use serde_json::Value;

const PAGE: &str = "src/Staging.Page.al";
const PAGE_TEXT: &str = r#"namespace ALTest.WorkOrders;

page 50145 "Staging Preview"
{
    SourceTable = "Work Order Staging";
    PageType = Card;
    layout
    {
        area(Content)
        {
            group(General)
            {
                field("Preview; Key"; /* 📦 */ Rec . "No.") { ApplicationArea = All; }
                field(Description; Rec./* order */Description) { ApplicationArea = All; }
                field(Total; Rec /* source */ .
                    Amount) { ApplicationArea = All; }
            }
        }
    }
}
"#;

const REPORT: &str = "src/WorkOrderProcessStaging.Report.al";
const QUERY: &str = "src/OrderSummary.Query.al";
const TABLE: &str = "src/WorkOrderStaging.Table.al";
const QUERY_TEXT: &str = r#"namespace ALTest.WorkOrders;

query 50144 "Order Summary"
{
    elements
    {
        dataitem(Orders; "Work Order Staging")
        {
            column(OrderNo; "No.") { }
            column(Description; /* view */ Description) { }
            filter(OnlyAmounts; Amount) { }
        }
    }
}
"#;

fn fixture(file: &str) -> String {
    std::fs::read_to_string(test_project_dir().join(file)).unwrap()
}

async fn setup() -> LspClient {
    let mut client = LspClient::spawn_zed(test_project_dir(), Value::Null)
        .await
        .unwrap();
    for file in [TABLE, REPORT] {
        client.open_file_no_wait(file, &fixture(file)).await;
    }
    client.open_file_no_wait(QUERY, QUERY_TEXT).await;
    client
}

fn at(text: &str, anchor: &str, part: &str) -> (u32, u32) {
    let byte = text.find(anchor).unwrap() + anchor.rfind(part).unwrap();
    let before = &text[..byte];
    (
        before.matches('\n').count() as u32,
        before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
    )
}

#[tokio::test]
async fn report_column_source_navigates_to_the_field() {
    let mut client = setup().await;
    let report = fixture(REPORT);
    let table = fixture(TABLE);
    let (line, col) = at(&report, "column(Description; Description)", "Description");
    let target = client
        .definition(REPORT, line, col + 1)
        .await
        .expect("report source definition");
    assert_eq!(
        definition_uri(&target),
        Some(client.file_uri(TABLE).as_str()),
        "{target}"
    );
    assert_eq!(
        definition_start_line(&target),
        Some(at(&table, "field(2; Description;", "Description").0)
    );
    let hover = client
        .hover(REPORT, line, col + 1)
        .await
        .expect("report source hover");
    assert!(
        hover_content(&hover).unwrap().contains("Description: Text"),
        "{hover}"
    );

    // Change just the column name, then ask about its source in the new buffer.
    let (_, alias) = at(&report, "column(Description;", "Description");
    client
        .change_range_no_wait(REPORT, (line, alias)..(line, alias + 11), r#""📦 Name""#)
        .await;
    let updated = report.replace("column(Description;", r#"column("📦 Name";"#);
    let (_, col) = at(&updated, r#"column("📦 Name"; Description)"#, "Description");
    let target = client
        .definition(REPORT, line, col + 2)
        .await
        .expect("renamed column source");
    assert_eq!(
        definition_uri(&target),
        Some(client.file_uri(TABLE).as_str())
    );
    let hover = client.hover(REPORT, line, col + 2).await.unwrap();
    assert_eq!(hover["range"]["start"]["character"], col);
    assert_eq!(hover["range"]["end"]["character"], col + 11);
    client.shutdown().await;
}

#[tokio::test]
async fn query_columns_and_filters_navigate_past_comments_and_quotes() {
    let mut client = setup().await;
    let table = fixture(TABLE);
    for (clause, source, field, ty) in [
        (
            r#"column(OrderNo; "No.")"#,
            r#""No.""#,
            r#"field(1; "No.";"#,
            "Code",
        ),
        (
            "column(Description; /* view */ Description)",
            "Description",
            "field(2; Description;",
            "Text",
        ),
        (
            "filter(OnlyAmounts; Amount)",
            "Amount",
            "field(5; Amount;",
            "Decimal",
        ),
    ] {
        let (line, col) = at(QUERY_TEXT, clause, source);
        let target = client
            .definition(QUERY, line, col + 1)
            .await
            .unwrap_or_else(|| panic!("{clause}"));
        assert_eq!(
            definition_uri(&target),
            Some(client.file_uri(TABLE).as_str()),
            "{clause}: {target}"
        );
        let (decl_line, decl_col) = at(&table, field, source);
        let range = &target[0]["targetSelectionRange"];
        assert_eq!(range["start"]["line"], decl_line, "{target}");
        assert_eq!(range["start"]["character"], decl_col, "{target}");
        let hover = client.hover(QUERY, line, col + 1).await.unwrap();
        assert!(
            hover_content(&hover).unwrap().contains(ty),
            "{clause}: {hover}"
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn renaming_a_table_field_keeps_the_exported_column_names() {
    let mut client = setup().await;
    let table = fixture(TABLE);
    let (line, col) = at(&table, "field(2; Description;", "Description");
    let refs = client.references(TABLE, line, col + 1).await;
    let edit = client
        .rename(TABLE, line, col + 1, "Summary")
        .await
        .unwrap();
    let changes = edit["documentChanges"].as_array().unwrap();
    for (file, text, clause) in [
        (REPORT, fixture(REPORT), "column(Description; Description)"),
        (
            QUERY,
            QUERY_TEXT.to_owned(),
            "column(Description; /* view */ Description)",
        ),
    ] {
        let (line, col) = at(&text, clause, "Description");
        let uri = client.file_uri(file);
        let hits: Vec<_> = refs
            .iter()
            .filter(|r| r["uri"] == uri && r["range"]["start"]["line"] == line)
            .collect();
        assert_eq!(hits.len(), 1, "{file}: {refs:?}");
        assert_eq!(hits[0]["range"]["start"]["character"], col);
        let change = changes
            .iter()
            .find(|ch| ch["textDocument"]["uri"] == uri)
            .unwrap_or_else(|| panic!("no edits to {file}: {edit}"));
        let result = apply_edits(&text, change["edits"].as_array().unwrap());
        assert_eq!(result, text.replace(" Description)", " Summary)"), "{file}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn page_fields_navigate_across_spaces_comments_and_line_breaks() {
    let mut client = setup().await;
    client.open_file_no_wait(PAGE, PAGE_TEXT).await;
    let table = fixture(TABLE);
    for (clause, source, field, ty) in [
        (r#"Rec . "No.""#, r#""No.""#, r#"field(1; "No.";"#, "Code"),
        (
            "Rec./* order */Description",
            "Description",
            "field(2; Description;",
            "Text",
        ),
        ("Amount)", "Amount", "field(5; Amount;", "Decimal"),
    ] {
        let (line, col) = at(PAGE_TEXT, clause, source);
        let target = client
            .definition(PAGE, line, col + 1)
            .await
            .unwrap_or_else(|| panic!("no definition for {clause}"));
        assert_eq!(
            definition_uri(&target),
            Some(client.file_uri(TABLE).as_str()),
            "{target}"
        );
        assert_eq!(
            definition_start_line(&target),
            Some(at(&table, field, source).0),
            "{clause}"
        );
        let hover = client
            .hover(PAGE, line, col + 1)
            .await
            .unwrap_or_else(|| panic!("no hover for {clause}"));
        assert!(hover_content(&hover).unwrap().contains(ty), "{hover}");
        assert_eq!(hover["range"]["start"]["character"], col);
        assert_eq!(
            hover["range"]["end"]["character"],
            col + source.encode_utf16().count() as u32
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn renaming_a_table_field_only_changes_the_controls_source() {
    let mut client = setup().await;
    client.open_file_no_wait(PAGE, PAGE_TEXT).await;
    let table = fixture(TABLE);
    let (line, col) = at(&table, "field(2; Description;", "Description");
    let (row, column) = at(PAGE_TEXT, "Rec./* order */Description", "Description");
    let refs = client.references(TABLE, line, col + 1).await;
    let uri = client.file_uri(PAGE);
    let page_refs: Vec<_> = refs.iter().filter(|r| r["uri"] == uri).collect();
    assert_eq!(page_refs.len(), 1, "{page_refs:?}");
    assert_eq!(
        page_refs[0]["range"]["start"],
        serde_json::json!({"line":row,"character":column})
    );
    let edit = client
        .rename(TABLE, line, col + 1, "Summary")
        .await
        .unwrap();
    let changes = edit["documentChanges"].as_array().unwrap();
    let change = changes
        .iter()
        .find(|e| e["textDocument"]["uri"] == uri)
        .unwrap_or_else(|| panic!("no edits to {PAGE}: {edit}"));
    let updated = apply_edits(PAGE_TEXT, change["edits"].as_array().unwrap());
    assert_eq!(updated, PAGE_TEXT.replace("*/Description)", "*/Summary)"));
    client.shutdown().await;
}
