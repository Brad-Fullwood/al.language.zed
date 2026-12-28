//! Edit only the current call, then ask for both the menu and the
//! parameter tip at that version, before any diagnostic notification.
use super::{find_position, start, FILE, SALES};
use al_test_harness::{completion_labels, LspClient};
use serde_json::Value;

const METHOD: &str = r#"    procedure RunTest(Ready: Boolean; EntryDate: Date)
    begin
        Rec.Validate(Blocked, Ready);
    end;

    local procedure Validate(Day: Date; Flag: Boolean)
    begin
    end;
}
"#;

#[derive(Debug, Copy, Clone)]
enum Target {
    Record,
    Local,
    Both,
}

struct CallLine<'a> {
    client: &'a mut LspClient,
    row: u32,
    col: u32,
    len: u32,
}

impl<'a> CallLine<'a> {
    async fn open(client: &'a mut LspClient, source: &str) -> Self {
        let initial = "Rec.Validate(Blocked, Ready)";
        client.change_file_no_wait(FILE, source).await;
        let (row, col) = find_position(source, initial).unwrap();
        Self {
            client,
            row,
            col,
            len: initial.encode_utf16().count() as u32,
        }
    }

    async fn replace(&mut self, next: &str) {
        let (row, col) = (self.row, self.col);
        self.client
            .change_range_no_wait(FILE, (row, col)..(row, col + self.len), next)
            .await;
        self.len = next.encode_utf16().count() as u32;
    }

    async fn type_call(&mut self, call: &str) -> (Vec<Value>, Value) {
        let (before, after) = call.split_once('|').unwrap();
        self.replace(&format!("{before}{after}")).await;
        let row = self.row;
        let cursor = self.col + before.encode_utf16().count() as u32;
        let result = self.client.completion(FILE, row, cursor).await;
        let help = self
            .client
            .signature_help(FILE, row, cursor)
            .await
            .unwrap_or_else(|| panic!("no signature for {call}"));
        (result, help)
    }
}

async fn type_calls(client: &mut LspClient, source: &str, cases: &[(&str, Target)]) {
    let mut line = CallLine::open(client, source).await;
    for &(call, target) in cases {
        let (result, help) = line.type_call(call).await;
        let mut labels = completion_labels(&result);
        labels.sort_unstable();
        let field = !matches!(target, Target::Local);
        let local = !matches!(target, Target::Record);
        let value = call.contains(',');
        if value {
            assert_eq!(labels, ["Ready", "false", "true"], "{call} {target:?}");
        } else {
            assert_eq!(labels.contains(&"Blocked"), field, "{call} {labels:?}");
            assert_eq!(labels.contains(&"EntryDate"), local, "{call} {labels:?}");
            assert!(!labels.contains(&"Ready"), "{call} {labels:?}");
        }
        let signatures: Vec<_> = help["signatures"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["label"].as_str())
            .collect();
        assert_eq!(
            signatures.iter().any(|s| s.starts_with("Record.")),
            field,
            "{call} {help}"
        );
        assert_eq!(
            signatures.contains(&"Validate(Day: Date; Flag: Boolean)"),
            local,
            "{call} {help}"
        );
        assert_eq!(help["activeParameter"], u32::from(value), "{call} {help}");
    }
}

#[tokio::test]
async fn switch_a_packaged_page_extension_between_record_and_local_parameters() {
    use Target::*;
    let (_project, mut client) = start(true).await;
    let source =
        format!("pageextension 50116 \"Ledger Card Ext\" extends \"Ledger Card\"\n{{\n{METHOD}");
    type_calls(
        &mut client,
        &source,
        &[
            ("SetRange(|)", Record),
            ("SetRange(Blocked, |)", Record),
            ("Validate(Bl|)", Record),
            ("Validate(Blocked, R|)", Record),
        ],
    )
    .await;
    type_calls(
        &mut client,
        &format!("#pragma implicitwith disable\n{source}"),
        &[
            ("Validate(En|)", Local),
            ("Validate(EntryDate, |)", Local),
            ("Rec.Validate(|)", Record),
            ("Rec.Validate(Blocked, |)", Record),
        ],
    )
    .await;
    client.shutdown().await;
}

#[tokio::test]
async fn the_table_allows_both_overloads_but_rec_cannot_call_a_local_procedure() {
    use Target::*;
    let (_project, mut client) = start(false).await;
    let table = SALES.replace("50111 \"First Ledger\"", "50118 \"Other Ledger\"");
    let source = format!("{}\n{METHOD}", table.trim_end().strip_suffix('}').unwrap());
    type_calls(
        &mut client,
        &source,
        &[
            ("Validate(|)", Both),
            ("Validate(EntryDate, |)", Local),
            ("Rec.Validate(|)", Record),
            ("Rec.Validate(Blocked, R|)", Record),
            ("this.Validate(|)", Both),
        ],
    )
    .await;
    client.shutdown().await;
}

#[tokio::test]
async fn field_changes_rebind_the_value_menu_and_the_highlighted_parameter() {
    let (_project, mut client) = start(false).await;
    let table = SALES
        .replace("50111 \"First Ledger\"", "50118 \"Other Ledger\"")
        .replace(
            "field(3;",
            "field(4; PostingDate; Date) { }\n        field(3;",
        );
    let method = METHOD.replace(
        "EntryDate: Date)",
        "EntryDate: Date; Details: ErrorInfo; CaptionText: Text)",
    );
    let source = format!("{}\n{method}", table.trim_end().strip_suffix('}').unwrap());
    let mut line = CallLine::open(&mut client, &source).await;
    // Keep four competing parameter types in scope. A useful menu excludes
    // each incompatible variable and the tip names the selected field type.
    for (call, expected, parameter, slot) in [
        (
            "Rec.Validate(Blocked, |)",
            &["Ready"][..],
            "NewValue: Boolean",
            1,
        ),
        (
            "Rec.Validate(PostingDate, |)",
            &["EntryDate"],
            "NewValue: Date",
            1,
        ),
        (
            "Rec.SetFilter(PostingDate, '%1..%2', EntryDate, |)",
            &["EntryDate"],
            "Value2: Date",
            3,
        ),
        (
            "Rec.SetFilter(Blocked, '%1', R|)",
            &["Ready"],
            "Value: Boolean",
            2,
        ),
        (
            "Rec.SetRange(\"No.\", CaptionText, |)",
            &["CaptionText"],
            "ToValue: Code[20]",
            2,
        ),
        (
            "Rec.ModifyAll(Name, CaptionText, |)",
            &["Ready"],
            "RunTrigger: Boolean",
            2,
        ),
        (
            "Rec.TestField(Blocked, |)",
            &["Ready", "Details"],
            "Value: Boolean",
            1,
        ),
        (
            "Rec.TestField(Blocked, true, |)",
            &["Details"],
            "ErrorInfo: ErrorInfo",
            2,
        ),
        ("Validate(Blocked, |)", &["Ready"], "NewValue: Boolean", 1),
    ] {
        let (items, help) = line.type_call(call).await;
        let labels = completion_labels(&items);
        for name in ["Ready", "EntryDate", "Details", "CaptionText"] {
            assert_eq!(
                labels.contains(&name),
                expected.contains(&name),
                "{call} {name} {labels:?}"
            );
        }
        let signatures = help["signatures"].as_array().unwrap();
        assert_eq!(help["activeParameter"], slot, "{call} {help}");
        let selected = &signatures[help["activeSignature"].as_u64().unwrap() as usize];
        assert_eq!(
            selected["parameters"][slot]["label"], parameter,
            "{call} {help}"
        );
        assert!(selected["label"].as_str().unwrap().contains(parameter));
        assert!(
            !signatures
                .iter()
                .any(|s| s["label"].as_str().unwrap().contains("Joker")),
            "{call} {help}"
        );
        if call.contains("TestField") {
            assert!(
                !signatures
                    .iter()
                    .any(|s| s["label"].as_str().unwrap().contains("Value: Integer")),
                "{call} {help}"
            );
        }
    }
    let (items, help) = line.type_call("Validate(PostingDate, |)").await;
    let labels = completion_labels(&items);
    assert!(
        labels.contains(&"EntryDate") && labels.contains(&"Ready"),
        "{labels:?}"
    );
    assert!(!labels.contains(&"Details") && !labels.contains(&"CaptionText"));
    let signatures = help["signatures"].as_array().unwrap();
    for value in ["NewValue: Date", "Flag: Boolean"] {
        assert!(
            signatures
                .iter()
                .any(|sig| sig["parameters"][1]["label"] == value),
            "{help}"
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn inline_labels_follow_testfield_and_each_setfilter_value() {
    let (_project, mut client) = start(false).await;
    let table = SALES.replace("50111 \"First Ledger\"", "50118 \"Other Ledger\"");
    let method = METHOD.replace("EntryDate: Date)", "EntryDate: Date; Details: ErrorInfo)");
    let source = format!("{}\n{method}", table.trim_end().strip_suffix('}').unwrap());
    let mut line = CallLine::open(&mut client, &source).await;
    for (call, labels) in [
        (r#"Rec.TestField("No.", 'X')"#, &["Field:", "Value:"][..]),
        ("Rec.TestField(Blocked, Ready)", &["Field:", "Value:"]),
        ("Rec.TestField(Blocked, Details)", &["Field:", "ErrorInfo:"]),
        (
            r#"Rec.TestField("No.", ErrorInfo.Create())"#,
            &["Field:", "ErrorInfo:"],
        ),
        (
            "Rec.TestField(Blocked, true, Details)",
            &["Field:", "Value:", "ErrorInfo:"],
        ),
        (
            r#"Rec.SetFilter("No.", '%1|%2|%3', 'X', 'Y', 'Z')"#,
            &["Field:", "String:", "Value:", "Value2:", "Value3:"],
        ),
        (
            r#"Rec.SetFilter("No.", '%1|%2', 'X', 'Y')"#,
            &["Field:", "String:", "Value:", "Value2:"],
        ),
        (
            r#"Rec.SetFilter("No.", '%1', 'X')"#,
            &["Field:", "String:", "Value:"],
        ),
    ] {
        line.replace(call).await;
        let hints = line.client.inlay_hints(FILE, line.row, line.row + 1).await;
        let actual: Vec<_> = hints.iter().map(|h| h["label"].as_str().unwrap()).collect();
        assert_eq!(actual, labels, "{call} {hints:?}");
    }
    client.shutdown().await;
}
