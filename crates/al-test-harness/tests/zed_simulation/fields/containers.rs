//! Replacing an argument leaves both the closing parenthesis and any
//! following arguments in Zed's buffer. Check each edit before a save.
use super::{at, hints::open, FILE};
use al_test_harness::completion_labels;

const SOURCE: &str = r#"namespace Dispatch.Tasks;
codeunit 50110 "Delivery Headers"
{
    procedure CheckAll()
    var
        Header: HttpHeaders;
        Parts: array[2] of Text;
        Titles: array[4] of Text[20];
        Cells: array[2, 3] of Text;
        Codes: array[2] of Code[10];
        Letters: array[2] of Char;
        Users: array[2] of SecretText;
        Numbers: array[2] of Decimal;
        Readable: List of [Text];
        Hidden: List of [SecretText];
        Secrets: Dictionary of [Text, SecretText];
        Dimensions: Dictionary of [Text, Text];
        Payload: JsonObject;
        Result: SecretText;
        KeyName: Text;
        Count: Integer;
        Found: Boolean;
    begin
        Found := Header.GetValues(/* 📦 */ KeyName, Readable);
        Found := Header.GetSecretValues(KeyName, Users);
        Count := ArrayLen(Parts);
        CompressArray(Titles);
        CopyArray(Parts, Titles, 1);
        UsePairs(Parts);
        UseMatrix(Cells);
        Found := Payload.WriteWithSecretsTo(Secrets, Result);
    end;

    local procedure UsePairs(var Pair: array[2] of Text)
    begin
    end;

    local procedure UseMatrix(Matrix: array[2, 3] of Text)
    begin
    end;
}
"#;

#[tokio::test]
async fn editing_array_calls_matches_source_and_compiled_tables() {
    let source = r#"codeunit 50114 "Edit Entries"
{
    procedure Arrange()
    var
        Ticket: Record "First Ledger";
        Choices: array[2] of Boolean;
        Grid: array[3,2] of Boolean;
        Days: array[2,3] of Date;
        Tags: List of [Text];
        Numbers: List of [Integer];
        Secrets: Dictionary of [Text, SecretText];
        Names: Dictionary of [Text, Text];
        Ready: Boolean;
        Due: Date;
    begin
        /* 🧾 */ Ticket.UseStages(Choices, Days, Tags, Secrets);
        Submit(Ticket.GetStages());
        Ready := Ticket.Blocked;
    end;
    local procedure Submit(Values: array[3] of Boolean) begin end;
}
"#
    .replace('\n', "\r\n");
    for packaged in [false, true] {
        let (_project, mut client) = super::start(packaged).await;
        client.change_file_no_wait(FILE, &source).await;
        for (index, marker, expected) in [
            (0, "UseStages(|Choices", "var Entries: array[2] of Boolean"),
            (1, "Choices, |Days", "Days: array[2,3] of Date"),
            (2, "Days, |Tags", "Labels: List of [Text]"),
            (
                3,
                "Tags, |Secrets",
                "Data: Dictionary of [Text, SecretText]",
            ),
        ] {
            let start @ (row, col) = at(&source, marker);
            let value = marker.split_once('|').unwrap().1;
            let mut previous = value;
            // Delete one argument, type its prefix and accept the suggestion.
            for typed in ["", &value[..1], value] {
                client
                    .change_range_no_wait(FILE, start..(row, col + previous.len() as u32), typed)
                    .await;
                previous = typed;
                let caret = col + typed.len() as u32;
                let tip = client.signature_help(FILE, row, caret).await.unwrap();
                assert_eq!(tip["activeParameter"], index, "{marker} {tip}");
                assert_eq!(
                    tip["signatures"][0]["parameters"][index]["label"], expected,
                    "package={packaged}, {marker} {tip}"
                );
                if typed != value {
                    let items = client.completion(FILE, row, caret).await;
                    assert_eq!(
                        completion_labels(&items),
                        [value],
                        "package={packaged}, {marker}"
                    );
                }
            }
        }

        // A Boolean field, a vector and a grid have distinct call sites.
        for (marker, expected) in [
            ("Submit(Ticket.|GetStages()", "GetStages"),
            ("Ready := Ticket.|Blocked", "Blocked"),
        ] {
            let start @ (row, col) = at(&source, marker);
            let old = marker.split_once('|').unwrap().1;
            client
                .change_range_no_wait(FILE, start..(row, col + old.len() as u32), "")
                .await;
            let items = client.completion(FILE, row, col).await;
            let names = completion_labels(&items);
            for member in ["GetStages", "GetGrid", "GetTags", "Blocked"] {
                assert_eq!(
                    names.contains(&member),
                    member == expected,
                    "package={packaged}, {marker} {member} in {names:?}"
                );
            }
            // Accept the real edit. Restoring the original by hand used to
            // hide that Zed left off the parentheses and triggered AA0008.
            let prefix = &expected[..3];
            client
                .change_range_no_wait(FILE, start..start, prefix)
                .await;
            let end = col + prefix.len() as u32;
            let items = client.completion(FILE, row, end).await;
            let selected = items.iter().find(|item| item["label"] == expected).unwrap();
            let edit = crate::arguments::completion_edit(
                selected,
                serde_json::json!({
                    "start":{"line":row,"character":col},
                    "end":{"line":row,"character":end}
                }),
            );
            let inserted = edit["newText"].as_str().unwrap();
            assert_eq!(inserted, old, "package={packaged}, {marker}: {selected}");
            client
                .change_range_no_wait(FILE, start..(row, end), inserted)
                .await;
        }
        client.shutdown().await;
    }
}

#[tokio::test]
async fn replacing_a_container_argument_offers_only_compiler_compatible_values() {
    let source = SOURCE.replace('\n', "\r\n");
    let (_project, mut client) = open(&source, &[]).await;
    // Verified with alc 18.1. Array rank matters for a declared parameter,
    // but dimensions and Text lengths need not be identical.
    for (marker, expected) in [
        ("📦 */ KeyName, |Readable", "Cells Parts Readable Titles"),
        ("GetSecretValues(KeyName, |Users", "Hidden Users"),
        (
            "ArrayLen(|Parts",
            "Cells Codes Letters Numbers Parts Titles Users",
        ),
        ("CompressArray(|Titles", "Cells Codes Letters Parts Titles"),
        ("CopyArray(|Parts", "Parts Titles"),
        ("CopyArray(Parts, |Titles", "Parts Titles"),
        ("UsePairs(|Parts", "Parts Titles"),
        ("UseMatrix(|Cells", "Cells"),
        ("WriteWithSecretsTo(|Secrets", "Secrets"),
    ] {
        let start @ (row, col) = at(&source, marker);
        let value = marker.split_once('|').unwrap().1;
        let end = (row, col + value.encode_utf16().count() as u32);
        client.change_range_no_wait(FILE, start..end, "").await;
        let items = client.completion(FILE, row, col).await;
        let mut names = completion_labels(&items);
        names.sort_unstable();
        assert_eq!(names.join(" "), expected, "{marker}");
        client.change_range_no_wait(FILE, start..start, value).await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn builtin_result_menu_selects_the_overload_that_can_fill_the_argument() {
    let source = r#"codeunit 50110 "Dispatch Flags"
{
    procedure Check()
    var
        Routing: Dictionary of [Text, Date];
        Flags: List of [Boolean];
        Slice: List of [Boolean];
        Due: Date;
    begin
        CheckDate(Routing.Get('A'));
        CheckFlag(Routing.Get('A', Due));
        CheckNames(Routing.Keys());
        CheckDays(Routing.Values());
        CheckFlags(Flags.GetRange(1, 1));
        CheckFlag(Flags.GetRange(1, 1, Slice));
    end;

    local procedure CheckDate(Value: Date) begin end;
    local procedure CheckFlag(Value: Boolean) begin end;
    local procedure CheckNames(Value: List of [Text]) begin end;
    local procedure CheckDays(Value: List of [Date]) begin end;
    local procedure CheckFlags(Value: List of [Boolean]) begin end;
}
"#;
    let (_project, mut client) = open(source, &[]).await;
    // Get and GetRange can return a value directly, or write it to a var
    // argument and return Boolean. The same label alone can't tell them apart.
    for (marker, expected, result) in [
        ("CheckDate(Routing.|Get('A')", "Get", "Date"),
        ("CheckFlag(Routing.|Get('A', Due)", "Get", "Boolean"),
        ("CheckNames(Routing.|Keys()", "Keys", "List of [Text]"),
        ("CheckDays(Routing.|Values()", "Values", "List of [Date]"),
        (
            "CheckFlags(Flags.|GetRange(1, 1)",
            "GetRange",
            "List of [Boolean]",
        ),
        (
            "CheckFlag(Flags.|GetRange(1, 1, Slice)",
            "GetRange",
            "Boolean",
        ),
    ] {
        let start @ (row, col) = at(source, marker);
        let call = marker.split_once('|').unwrap().1;
        let end = (row, col + call.encode_utf16().count() as u32);
        let dot = (row, col - 1);
        client.change_range_no_wait(FILE, dot..end, "").await;
        client.change_range_no_wait(FILE, dot..dot, ".").await;
        let items = client.triggered_completion(FILE, row, col, '.').await;
        let labels = completion_labels(&items);
        let matches: Vec<_> = items
            .iter()
            .filter(|item| item["label"] == expected)
            .collect();
        assert_eq!(matches.len(), 1, "{marker}: {labels:?}");
        let detail = matches[0]["detail"].as_str().unwrap();
        assert!(
            detail.ends_with(&format!("): {result}")),
            "{marker}: {detail}"
        );
        if result == "Boolean" {
            assert!(detail.contains("var "), "{marker}: {detail}");
            assert!(
                !labels
                    .iter()
                    .any(|label| matches!(*label, "Count" | "Keys" | "Values" | "Clear")),
                "{marker}: {labels:?}"
            );
        } else {
            assert_eq!(labels, [expected], "{marker}");
        }
        client.change_range_no_wait(FILE, start..start, call).await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn signature_tracks_a_list_or_array_and_a_value_before_an_existing_comma() {
    let (_project, mut client) = open(SOURCE, &[]).await;
    for (marker, values) in [
        (
            "📦 */ KeyName, |Readable",
            &[
                ("Readable", "List of [Text]"),
                ("Titles", "array[] of Text"),
                ("Cells", "array[] of Text"),
                ("Readable", "List of [Text]"),
            ][..],
        ),
        (
            "GetSecretValues(KeyName, |Users",
            &[
                ("Users", "array[] of SecretText"),
                ("Hidden", "List of [SecretText]"),
                ("Users", "array[] of SecretText"),
            ],
        ),
        (
            "WriteWithSecretsTo(|Secrets",
            &[("Secrets", "Dictionary of [Text, SecretText]")],
        ),
    ] {
        let start @ (row, col) = at(SOURCE, marker);
        let mut old = marker.split_once('|').unwrap().1;
        for &(value, ty) in values {
            if value != old {
                client
                    .change_range_no_wait(FILE, start..(row, col + old.len() as u32), value)
                    .await;
            }
            let tip = client
                .signature_help(FILE, row, col + value.len() as u32)
                .await
                .unwrap();
            let active = tip["activeSignature"].as_u64().unwrap() as usize;
            let param = tip["activeParameter"].as_u64().unwrap() as usize;
            assert_eq!(tip["signatures"].as_array().unwrap().len(), 2);
            let label = tip["signatures"][active]["parameters"][param]["label"]
                .as_str()
                .unwrap();
            assert!(
                label.ends_with(&format!(": {ty}")),
                "{marker} {value}: {label}"
            );
            old = value;
        }
    }
    client.shutdown().await;
}
