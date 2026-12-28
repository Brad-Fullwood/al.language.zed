//! When the user edits the third argument, Zed needs the declared parameter
//! index for highlighting and the actual expression position for the hint.
use super::{at, hints::open, FILE};
use al_test_harness::completion_labels;
use serde_json::json;

const CALLS: &str = r#"namespace Dispatch.Tasks;
codeunit 50110 "Edit Batches"
{
    procedure TryBatch()
    var
        Lines: List of [Text];
        Flags: List of [Boolean];
        Enabled: Boolean;
        CaptionText: Text;
        Separator: Text;
        Column: Integer;
        Ref: RecordRef;
        Ledger: Record "First Ledger";
    begin
        Lines := CaptionText.Split(Separator, '📦', '::');
        Lines.AddRange('Pallet', CaptionText, 'Shelf', Separator);
        Flags.AddRange(true, false, /* ready */ Enabled, false);
        Ref.AddLoadFields(1, 2, 3, Column);
        Ledger.SetLoadFields("No.", Name, Blocked);
        Enabled := Ledger.SetCurrentKey("No.", Name, Blocked);
        Message('%1 / %2 / %3', CaptionText, Enabled, Column);
        Flags.AddRange(Flags);
    end;
}
"#;

#[tokio::test]
async fn repeated_arguments_keep_their_type_when_deleted_and_retyped() {
    let source = CALLS.replace('\n', "\r\n");
    let (_project, mut client) = open(&source, &[(super::FIRST, super::SALES)]).await;
    for (marker, value, expected, rejected) in [
        ("'📦', |'::'", "'::'", "Separator", "Column"),
        ("'Shelf', |Separator", "Separator", "CaptionText", "Lines"),
        ("*/ |Enabled", "Enabled", "true", "Column"),
        ("Enabled, |false", "false", "Enabled", "Flags"),
        ("3, |Column", "Column", "Column", "CaptionText"),
        ("Name, |Blocked", "Blocked", "Blocked", "Flags"),
    ] {
        let start @ (row, col) = at(&source, marker);
        let end = (row, col + value.encode_utf16().count() as u32);
        client.change_range_no_wait(FILE, start..end, "").await;
        let menu = client.completion(FILE, row, col).await;
        let labels = completion_labels(&menu);
        assert!(
            labels.contains(&expected) && !labels.contains(&rejected),
            "{marker} wanted {expected}, excluded {rejected}, got {} labels",
            labels.len()
        );
        client.change_range_no_wait(FILE, start..start, value).await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn repeated_argument_hints_and_highlights_agree_with_the_declared_signature() {
    let source = CALLS.replace('\n', "\r\n");
    let (_project, mut client) = open(&source, &[(super::FIRST, super::SALES)]).await;
    for (marker, index, label) in [
        ("'📦', |'::'", 0usize, "Separators"),
        ("'Shelf', |Separator", 1, "Values"),
        ("*/ |Enabled", 1, "Values"),
        ("Enabled, |false", 1, "Values"),
        ("3, |Column", 0, "Fields"),
        ("SetLoadFields(\"No.\", Name, |Blocked", 0, "Fields"),
        ("SetCurrentKey(\"No.\", Name, |Blocked", 1, "Field2"),
        ("Enabled, |Column", 1, "Value"),
    ] {
        let (row, col) = at(&source, marker);
        let tip = client.signature_help(FILE, row, col).await.unwrap();
        let active = tip["activeSignature"].as_u64().unwrap() as usize;
        let sig = &tip["signatures"][active];
        assert_eq!(tip["activeParameter"], index, "{marker} {tip}");
        assert_eq!(sig["activeParameter"], index, "{marker} {sig}");
        assert!(
            sig["parameters"][index]["label"]
                .as_str()
                .unwrap()
                .starts_with(label),
            "{marker} {sig}"
        );
        let hints = client
            .inlay_hints_in_range(FILE, (row, col)..(row, col + 1))
            .await;
        assert_eq!(hints.len(), 1, "{marker} {hints:?}");
        assert_eq!(hints[0]["position"], json!({"line":row, "character":col}));
        assert_eq!(hints[0]["label"], format!("{label}:"));
    }
    client.shutdown().await;
}

#[tokio::test]
async fn changing_a_list_to_one_value_rebinds_the_optional_tail() {
    let (_project, mut client) = open(CALLS, &[(super::FIRST, super::SALES)]).await;
    let start @ (row, col) = at(CALLS, "AddRange(|Flags");
    let mut old = "Flags";
    for (value, names) in [
        ("true", &["Value:"][..]),
        ("Enabled", &["Value:"]),
        ("true, false, Enabled", &["Value:", "Values:", "Values:"]),
        ("Fl", &["Value:"]),
        ("Flags", &["Values:"]),
        ("Flag", &["Value:"]),
        ("FlagsX", &["Value:"]),
        ("Flags", &["Values:"]),
    ] {
        client
            .change_range_no_wait(FILE, start..(row, col + old.len() as u32), value)
            .await;
        let hints = client.inlay_hints(FILE, row, row + 1).await;
        let labels: Vec<_> = hints
            .iter()
            .map(|hint| hint["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, names, "AddRange({value})");
        let tip = client
            .signature_help(FILE, row, col + value.len() as u32)
            .await
            .unwrap();
        let active = tip["activeSignature"].as_u64().unwrap() as usize;
        let selected = &tip["signatures"][active];
        let first = selected["parameters"][0]["label"].as_str().unwrap();
        assert!(first.starts_with(names[0]), "{value} {tip}");
        assert_eq!(tip["signatures"].as_array().unwrap().len(), 2);
        old = value;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn only_a_finished_argument_can_change_the_displayed_overload() {
    let source = r#"namespace Dispatch.Tasks;
codeunit 50110 "Edit Choices"
{
    procedure Pick()
    var
        DeliveryDate: Date;
        Instructions: Text;
        Lines: List of [Text];
    begin
        Accept(DeliveryDate);
        Accept(/* 📦 */ Instructions /* note */);
        Accept(Lines.Get(1));
        Accept(false,
            Instructions);
        Lines := Instructions.Split(Lines);
    end;

    local procedure Accept(Publish: Boolean)
    begin
    end;
    local procedure Accept(Planned: Date)
    begin
    end;
    local procedure Accept(Note: Text)
    begin
    end;
    local procedure Accept(Confirmed: Boolean; Due: Date)
    begin
    end;
    local procedure Accept(Confirmed: Boolean; Remark: Text)
    begin
    end;
}
"#
    .replace('\n', "\r\n");
    let (_project, mut client) = open(&source, &[]).await;
    for (marker, name, count) in [
        ("Accept(|DeliveryDate", "Publish: Boolean", 1),
        ("Accept(Del|iveryDate", "Publish: Boolean", 1),
        ("Accept(DeliveryDate|", "Planned: Date", 1),
        ("📦 */ Instructions|", "Note: Text", 1),
        ("Instructions /* note */|", "Note: Text", 1),
        ("Lines.Get(1|)", "Index: Integer", 1),
        ("Lines.Get(1)|", "Note: Text", 1),
        ("            Ins|tructions", "Due: Date", 2),
        ("            Instructions|", "Remark: Text", 2),
        ("Split(Lines|", "Separators: List of [Text]", 1),
    ] {
        let (row, col) = at(&source, marker);
        let tip = client.signature_help(FILE, row, col).await.unwrap();
        let selected = &tip["signatures"][tip["activeSignature"].as_u64().unwrap() as usize];
        let params = selected["parameters"].as_array().unwrap();
        let index = tip["activeParameter"].as_u64().unwrap() as usize;
        assert_eq!(params.len(), count, "{marker} {selected}");
        assert_eq!(params[index]["label"], name, "{marker} {selected}");
    }
    client.shutdown().await;
}
