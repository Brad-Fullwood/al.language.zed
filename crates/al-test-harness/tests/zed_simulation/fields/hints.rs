//! Exercise Zed's inlay requests before and immediately after each edit.
use super::{at, manifest, FILE};
use al_test_harness::LspClient;
use serde_json::json;
use std::fs;

const WINDOW: &str = r#"namespace Dispatch.Tasks;
codeunit 50110 "Hint Calls"
{
    procedure RunTest()
    begin
        Deliver(1, 'Cold', true);
        Deliver(/* 📦 */ 2, /* handling */ 'Cool', false);
        Deliver(
            3, // quantity
            'Fragile',
            true);
        Pair(4, 5); Pair(6, 7);
        Pair(Pick(8, 9), Pick(10, 11));
        "Print ""Tags"""('✨ Stock', 12);
    end;

    local procedure Deliver(Quantity: Integer; Instructions: Text; Urgent: Boolean)
    begin
    end;

    local procedure Pair(LeftValue: Integer; RightValue: Integer)
    begin
    end;

    local procedure Pick(A: Integer; B: Integer): Integer
    begin
        exit(A + B);
    end;

    local procedure "Print ""Tags"""("Body, Text": Text; "Tag; Count": Integer)
    begin
    end;
}
"#;

const CALLER: &str = r#"namespace Dispatch.Tasks;
using Dispatch.Core;

codeunit 50110 "Job Runner"
{
    procedure RunTest()
    var
        Printer: Codeunit Dispatch.Core.Printer;
        Factory: Codeunit "Printer Factory";
        Tickets: Record "Print Ledger";
    begin
        Put(1);
        Printer.Put(2);
        Factory.GetPrinter().Put(3);
        Tickets.Put(4);
        Tickets.MarkReady(true);
        MarkReady(false);
        SetRange(5, 6);
        Tickets.SetRange("Entry No.", 7, 8);
        Tickets.Validate("Entry No.", 9);
        Validate(10, 11);
        Printer.ShowLine(12);
    end;

    local procedure Put(LocalCount: Integer)
    begin
    end;

    local procedure SetRange(LeftValue: Integer; RightValue: Integer)
    begin
    end;

    local procedure Validate(Limit: Integer; Copies: Integer)
    begin
    end;

    local procedure MarkReady(LocalFlag: Boolean)
    begin
    end;
}
codeunit 50111 "Another Job"
{
    procedure RunTest()
    begin
        Put(13);
    end;

    local procedure Put(OtherCount: Integer)
    begin
    end;
}
"#;

const HELPERS: &str = r#"namespace Dispatch.Core;
codeunit 50112 Printer
{
    procedure Put(Copies: Integer)
    begin
    end;

    procedure ShowLine(Preview: Integer)
    begin
    end;
}
codeunit 50113 "Printer Factory"
{
    procedure GetPrinter(): Codeunit Printer
    var
        Device: Codeunit Printer;
    begin
        exit(Device);
    end;
    procedure ShowLine(FactoryOnly: Integer)
    begin
    end;
}
"#;

const LEDGER: &str = r#"namespace Dispatch.Core;
table 50114 "Print Ledger"
{
    fields { field(1; "Entry No."; Integer) { } }
    keys { key(PK; "Entry No.") { Clustered = true; } }

    procedure Put(EntryNumber: Integer)
    begin
    end;
}
"#;

const EXTRA: &str = r#"namespace Dispatch.Tasks;
tableextension 50115 "Add Ready" extends Dispatch.Core."Print Ledger"
{
    procedure MarkReady(IsReady: Boolean)
    begin
    end;
}
"#;

pub(super) async fn open(source: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, LspClient) {
    let project = tempfile::tempdir().unwrap();
    let mut app = manifest();
    app["features"] = json!(["NoImplicitWith"]);
    fs::write(project.path().join("app.json"), app.to_string()).unwrap();
    fs::write(project.path().join(FILE), source).unwrap();
    for (name, content) in files {
        fs::write(project.path().join(name), content).unwrap();
    }
    let mut client = LspClient::spawn_zed(
        project.path(),
        json!({
            "enableCodeAnalysis": false,
            "inlayHints": {"parameterNames": true, "returnTypes": true},
        }),
    )
    .await
    .unwrap();
    client.open_file_no_wait(FILE, source).await;
    (project, client)
}

#[tokio::test]
async fn adjacent_windows_split_a_call_without_duplicating_labels() {
    let source = WINDOW.replace('\n', "\r\n");
    let (_project, mut client) = open(&source, &[]).await;
    let anchors = [
        ("*/ |2", "Quantity:"),
        ("*/ |'Cool'", "Instructions:"),
        ("'Cool', |false", "Urgent:"),
        ("|3, // quantity", "Quantity:"),
        ("|'Fragile'", "Instructions:"),
        ("            |true);", "Urgent:"),
        ("Pair(|4", "LeftValue:"),
        ("4, |5", "RightValue:"),
        ("Pair(|6", "LeftValue:"),
        ("6, |7", "RightValue:"),
        ("Pair(|Pick", "LeftValue:"),
        ("Pick(|8", "A:"),
        ("8, |9", "B:"),
        (", |Pick(10", "RightValue:"),
        ("Pick(|10", "A:"),
        ("10, |11", "B:"),
        ("|'✨ Stock'", "Body, Text:"),
        ("'✨ Stock', |12", "Tag; Count:"),
        ("B: Integer)|: Integer", ": Integer"),
    ]
    .map(|(marker, label)| (at(&source, marker), label));
    let mut combined = Vec::new();
    let end = (source.lines().count() as u32, 0);
    for (index, &((line, character), label)) in anchors.iter().enumerate() {
        let start = (line, character);
        let until = anchors.get(index + 1).map_or(end, |next| next.0);
        let hints = client.inlay_hints_in_range(FILE, start..until).await;
        assert_eq!(hints.len(), 1, "{label} in {start:?}..{until:?}: {hints:?}");
        assert_eq!(
            hints[0]["position"],
            json!({ "line": line, "character": character })
        );
        assert_eq!(hints[0]["label"], label);
        combined.extend(hints);
    }
    assert_eq!(
        client.inlay_hints_in_range(FILE, anchors[0].0..end).await,
        combined
    );
    assert!(client
        .inlay_hints_in_range(FILE, anchors[0].0..anchors[0].0)
        .await
        .is_empty());
    client.shutdown().await;
}

async fn check_call(client: &mut LspClient, source: &str, marker: &str, expected: &[&str]) {
    let (row, col) = at(source, marker);
    let tip = client.signature_help(FILE, row, col).await;
    let hints = client.inlay_hints(FILE, row, row + 1).await;
    let labels: Vec<_> = hints.iter().map(|h| h["label"].as_str().unwrap()).collect();
    assert_eq!(labels, expected, "{marker} {tip:?}");
    if expected.is_empty() {
        assert!(tip.is_none(), "{marker} {tip:?}");
        return;
    }
    let tip = tip.unwrap();
    let selected = tip["activeSignature"].as_u64().unwrap_or(0) as usize;
    let params = &tip["signatures"][selected]["parameters"];
    for (index, name) in expected.iter().enumerate() {
        assert!(
            params[index]["label"]
                .as_str()
                .is_some_and(|label| label.starts_with(name)),
            "{marker} {name} {tip}"
        );
    }
}

#[tokio::test]
async fn inline_labels_follow_the_same_receiver_as_signature_help_after_edits() {
    let (_project, mut client) = open(
        CALLER,
        &[
            ("Helpers.Codeunit.al", HELPERS),
            ("Ledger.Table.al", LEDGER),
            ("Extra.TableExt.al", EXTRA),
        ],
    )
    .await;
    for (marker, labels) in [
        ("Put(|1);", &["LocalCount:"][..]),
        ("Put(|2);", &["Copies:"]),
        ("Put(|3);", &["Copies:"]),
        ("Put(|4);", &["EntryNumber:"]),
        ("MarkReady(|true", &["IsReady:"]),
        ("MarkReady(|false", &["LocalFlag:"]),
        ("SetRange(|5", &["LeftValue:", "RightValue:"]),
        ("Tickets.SetRange(|", &["Field:", "FromValue:", "ToValue:"]),
        ("Tickets.Validate(|", &["Field:", "NewValue:"]),
        ("Validate(|10", &["Limit:", "Copies:"]),
        ("Put(|13", &["OtherCount:"]),
        ("ShowLine(|12", &["Preview:"]),
    ] {
        check_call(&mut client, CALLER, marker, labels).await;
    }
    let (row, col) = at(CALLER, "|Printer.ShowLine");
    for (receiver, names) in [
        ("Factory", &["FactoryOnly:"][..]),
        ("Missing", &[]),
        ("Printer", &["Preview:"]),
    ] {
        client
            .change_range_no_wait(FILE, (row, col)..(row, col + 7), receiver)
            .await;
        check_call(&mut client, CALLER, "ShowLine(|12", names).await;
    }
    // Retype the same call with line breaks and comments in each gap.
    let mut source = CALLER.to_string();
    let start = at(CALLER, "|Printer.ShowLine");
    for replacement in [
        "Printer\n            .ShowLine",
        "Printer.\n            ShowLine",
        "Printer /* local */ .ShowLine",
        "Printer. /* 📦 */ ShowLine",
        "Printer.ShowLine /* count */ ",
        "Factory.GetPrinter()\n            .ShowLine",
        "Printer.ShowLine",
    ] {
        let end = at(&source, "|(12);");
        client
            .change_range_no_wait(FILE, start..end, replacement)
            .await;
        source = CALLER.replace("Printer.ShowLine", replacement);
        check_call(&mut client, &source, "(|12);", &["Preview:"]).await;
    }
    client.shutdown().await;
}
