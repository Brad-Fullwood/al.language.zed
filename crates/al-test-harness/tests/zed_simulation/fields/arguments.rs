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

pub(super) struct CallLine<'a> {
    client: &'a mut LspClient,
    source: &'a str,
    initial: &'a str,
    row: u32,
    col: u32,
    len: u32,
}

impl<'a> CallLine<'a> {
    async fn open(client: &'a mut LspClient, source: &'a str) -> Self {
        client.change_file_no_wait(FILE, source).await;
        Self::at(client, source, "Rec.Validate(Blocked, Ready)")
    }

    pub(super) fn at(client: &'a mut LspClient, source: &'a str, initial: &'a str) -> Self {
        let (row, col) = find_position(source, initial).unwrap();
        Self {
            client,
            source,
            initial,
            row,
            col,
            len: initial.encode_utf16().count() as u32,
        }
    }

    pub(super) async fn replace(&mut self, next: &str) {
        let (row, col) = (self.row, self.col);
        self.client
            .change_range_no_wait(FILE, (row, col)..(row, col + self.len), next)
            .await;
        self.len = next.encode_utf16().count() as u32;
    }

    /// Apply the same UTF-16 edit to a copy of the complete file and to
    /// the live server. The next keystroke starts at the accepted version.
    pub(super) async fn accept_value(
        &mut self,
        before: &str,
        prefix: &str,
        label: &str,
        expected: &str,
    ) -> (Vec<Value>, Option<Value>) {
        let after = if before.contains(":=") { "" } else { ")" };
        let typed = format!("{before}{prefix}{after}");
        self.replace(&typed).await;
        let start = self.col + before.encode_utf16().count() as u32;
        let end = start + prefix.encode_utf16().count() as u32;
        let cursor = end - u32::from(prefix.ends_with('"'));
        let items = self.client.completion(FILE, self.row, cursor).await;
        let help = if after.is_empty() {
            None
        } else {
            self.client.signature_help(FILE, self.row, cursor).await
        };
        let item = items
            .iter()
            .find(|i| i["label"] == label)
            .unwrap_or_else(|| {
                panic!("{typed} missing {label} in {:?}", completion_labels(&items))
            });
        let (edit, range) = accepted_edit(item, self.row, start, before, prefix);
        let accepted = format!("{before}{expected}{after}");
        let applied = al_test_harness::apply_edits(
            &self.source.replace(self.initial, &typed),
            std::slice::from_ref(&edit),
        );
        assert_eq!(
            applied,
            self.source.replace(self.initial, &accepted),
            "{typed} {item}"
        );
        self.client
            .change_range_no_wait(FILE, range, edit["newText"].as_str().unwrap())
            .await;
        self.len = accepted.encode_utf16().count() as u32;
        (items, help)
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

fn accepted_edit(
    item: &Value,
    row: u32,
    start: u32,
    before: &str,
    prefix: &str,
) -> (Value, std::ops::Range<(u32, u32)>) {
    use super::super::arguments::completion_edit;
    use serde_json::json;

    // After :: the auto-paired quotes enclose a single name. A qualifier
    // or a numeric ordinal must replace both delimiters instead.
    let quoted = prefix.starts_with('"');
    let inset = u32::from(quoted && before.ends_with("::"));
    let end = start + prefix.encode_utf16().count() as u32 - inset;
    let start = start + inset;
    if quoted || prefix == "%" {
        assert!(item.get("textEdit").is_some(), "{before}{prefix} {item}");
    }
    let pos = |column| json!({"line":row, "character":column});
    let edit = completion_edit(item, json!({"start":pos(start), "end":pos(end)}));
    (edit, (row, start)..(row, end))
}

#[tokio::test]
async fn accepting_option_values_replaces_the_typed_prefix_and_keeps_the_right_field() {
    for packaged in [false, true] {
        let (_project, mut client) = start(packaged).await;
        let source = super::EDIT.replace("Sales: Record", r#""Sales Entry", Sales: Record"#);
        let initial = "Sales.Validate(Name, Name)";
        client.change_file_no_wait(FILE, &source).await;
        let mut line = CallLine::at(&mut client, &source, initial);
        for (before, prefix, label, expected) in [
            (
                r#"Sales.Validate("Rate Format", "#,
                "be",
                "begin",
                r#"Sales."Rate Format"::"begin""#,
            ),
            (
                r#""Sales Entry".Validate("Rate Format", "#,
                r#""be""#,
                "begin",
                r#""Sales Entry"."Rate Format"::"begin""#,
            ),
            (
                r#"Sales.Validate("Rate Format", Sales."Rate Format"::"#,
                r#""A""#,
                "A::B",
                r#""A::B""#,
            ),
            (
                r#"Sales.Validate("Rate Format", "#,
                "%",
                "%",
                r#"Sales."Rate Format"::"%""#,
            ),
        ] {
            let (items, help) = line.accept_value(before, prefix, label, expected).await;
            let help = help.unwrap();
            let selected = &help["signatures"][help["activeSignature"].as_u64().unwrap() as usize];
            assert_eq!(help["activeParameter"], 1, "{before}{prefix} {help}");
            assert_eq!(selected["parameters"][1]["label"], "NewValue: Option");
            let mut names = completion_labels(&items);
            names.sort_unstable();
            assert_eq!(
                names,
                ["%", "A::B", "Amount", "begin"],
                "{before}{prefix} package={packaged}"
            );
        }
        client.shutdown().await;
    }
}

#[tokio::test]
async fn a_dot_in_an_enum_name_is_distinct_from_a_namespace_while_typing() {
    use std::fs;

    let project = tempfile::tempdir().unwrap();
    let initial = "Rows[1].Stage := Rows[1].Previous";
    let source = r#"namespace Shipping;
codeunit 50118 ShippingDesk
{
    procedure Edit()
    var
        Rows: array[2] of Record "Shipping Header";
    begin
        /* 📦 */ Rows[1].Stage := Rows[1].Previous;
    end;
}"#;
    let root = project.path();
    fs::write(root.join("app.json"), super::manifest().to_string()).unwrap();
    for (file, contents) in [
        (FILE, source),
        (
            "Stage.Enum.al",
            r#"namespace Warehouse;
enum 50116 StageKind { value(0; Draft) { } value(1; "In Transit") { } }"#,
        ),
        (
            "Local.Enum.al",
            r#"namespace Shipping;
enum 50117 "Warehouse.StageKind" { value(0; Requested) { } value(1; "To Collect") { } }"#,
        ),
        (
            "Header.Table.al",
            r#"namespace Shipping;
table 50119 "Shipping Header"
{
    fields
    {
        field(1; "No."; Code[10]) { }
        field(2; Stage; Enum Warehouse.StageKind) { }
        field(3; Previous; Enum Warehouse.StageKind) { }
        field(4; LocalStage; Enum "Warehouse.StageKind") { }
    }
}"#,
        ),
    ] {
        fs::write(root.join(file), contents).unwrap();
    }
    let mut client = LspClient::spawn_zed(root, serde_json::json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, source).await;
    let mut line = CallLine::at(&mut client, source, initial);
    for (before, prefix, label, expected) in [
        (
            "Rows[1].Stage := ",
            "In",
            "In Transit",
            r#"Enum::Warehouse."StageKind"::"In Transit""#,
        ),
        (
            "Rows[1].Validate(LocalStage, ",
            r#""To""#,
            "To Collect",
            r#"Enum::"Warehouse.StageKind"::"To Collect""#,
        ),
        (
            "Rows[1].Stage := Rows[1].Stage::",
            r#""In""#,
            "In Transit",
            r#""In Transit""#,
        ),
        (
            "Rows[1].LocalStage := Enum::\"Warehouse.StageKind\"::",
            "Re",
            "Requested",
            "Requested",
        ),
        (
            "Rows[1].Stage := Enum::Warehouse.StageKind::",
            "Dr",
            "Draft",
            "Draft",
        ),
    ] {
        let (items, _) = line.accept_value(before, prefix, label, expected).await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        let want = if matches!(label, "Requested" | "To Collect") {
            ["Requested", "To Collect"]
        } else {
            ["Draft", "In Transit"]
        };
        assert_eq!(labels, want, "{before}{prefix}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn an_import_in_the_caller_cannot_redirect_a_packaged_enum_field() {
    use serde_json::json;
    use std::fs;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let packages = root.join(".alpackages");
    fs::create_dir(&packages).unwrap();
    let id = "ea744782-7408-413a-a63a-a6c93e2e4ca9";
    let supply_id = "a2239a1b-ef09-44f5-95f1-3e3a6a0fb6cb";
    let mut manifest = super::manifest();
    manifest["dependencies"] = json!([
        {"id":id,"name":"Logistics","publisher":"Tests","version":"1.0.0.0"},
        {"id":supply_id,"name":"Supply","publisher":"Tests","version":"1.0.0.0"}
    ]);
    fs::write(root.join("app.json"), manifest.to_string()).unwrap();
    let supply = json!({"Namespaces":[{"Name":"Supply","EnumTypes":[
        {"Id":50173,"Name":"StageKind","Values":[
            {"Name":"Allocated","Ordinal":0},{"Ordinal":1},{"Name":" ","Ordinal":2}
        ]}
    ]}]});
    let app =
        super::super::symbol_package::symbol_package_with_source(supply_id, "Supply", supply, &[]);
    fs::write(packages.join("Tests_Supply_1.0.0.0.app"), app).unwrap();
    let allocation =
        json!({"Name":"Enum","Subtype":{"Name":"StageKind","Id":50173,"ModuleId":supply_id}});
    let symbols = json!({"Namespaces":[
        {"Name":"Warehouse","EnumTypes":[{"Id":50156,"Name":"StageKind",
            "Values":[{"Name":"Draft","Ordinal":0},{"Name":"In Transit","Ordinal":1}]
        }]},
        {"Name":"Shipping","Tables":[{"Id":50158,"Name":"Stock Line","Fields":[
            {"Id":2,"Name":"Stage","TypeDefinition":{
                "Name":"Enum","Subtype":{"Name":"StageKind","Id":50156}
            }},
            {"Id":3,"Name":"Allocation","TypeDefinition":allocation}
        ],"Methods":[
            {"Name":"Allocate","Parameters":[{"Name":"Needed","TypeDefinition":allocation}]},
            {"Name":"GetStage","Parameters":[{"Name":"Needed","TypeDefinition":allocation}],"ReturnTypeDefinition":allocation},
            {"Name":"CurrentStage","ReturnTypeDefinition":allocation}
        ]}]}
    ]});
    let app =
        super::super::symbol_package::symbol_package_with_source(id, "Logistics", symbols, &[]);
    fs::write(packages.join("Tests_Logistics_1.0.0.0.app"), app).unwrap();
    fs::write(
        root.join("Delivery.Enum.al"),
        r#"namespace Delivery;
enum 50168 StageKind { value(0; Picking) { } value(1; Shipped) { } }"#,
    )
    .unwrap();
    let source = r#"namespace Client;
using Delivery;
codeunit 50164 "Review Stock"
{
    procedure Review()
    var
        Header: Record Shipping."Stock Line";
        Desired: Enum Warehouse.StageKind;
        SupplyStage: Enum Supply.StageKind;
        Own: Enum StageKind;
    begin
        Header.Stage := Desired;
    end;
}"#;
    fs::write(root.join(FILE), source).unwrap();
    let mut client = LspClient::spawn_zed(root, json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, source).await;
    let mut line = CallLine::at(&mut client, source, "Header.Stage := Desired");
    for before in [
        "Header.Stage := ",
        "Header.Validate(Stage, ",
        "Header.SetRange(Stage, ",
    ] {
        let (items, _) = line
            .accept_value(
                before,
                "Dr",
                "Draft",
                r#"Enum::Warehouse."StageKind"::Draft"#,
            )
            .await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        assert_eq!(labels, ["Desired", "Draft", "In Transit"], "{before}");
    }
    for before in [
        "Header.Allocation := ",
        "Header.Validate(Allocation, ",
        "Header.Allocate(",
    ] {
        let (items, _) = line
            .accept_value(
                before,
                "All",
                "Allocated",
                r#"Enum::Supply."StageKind"::Allocated"#,
            )
            .await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        assert_eq!(labels, [" ", "Allocated", "SupplyStage"], "{before}");
    }
    let (items, _) = line
        .accept_value(
            "Header.Allocation := Header.",
            "Cu",
            "CurrentStage",
            "CurrentStage()",
        )
        .await;
    let mut labels = completion_labels(&items);
    labels.sort_unstable();
    assert_eq!(labels, ["Allocation", "CurrentStage", "GetStage"]);
    line.accept_value(
        "Header.Allocation := Header.Allocation::",
        "",
        " ",
        r#"" ""#,
    )
    .await;
    let (items, _) = line
        .accept_value(
            "Header.Stage := Header.Stage::",
            r#""In""#,
            "In Transit",
            r#""In Transit""#,
        )
        .await;
    assert_eq!(completion_labels(&items), ["Draft", "In Transit"]);
    let (items, _) = line
        .accept_value("Own := ", "Pi", "Picking", "Enum::StageKind::Picking")
        .await;
    let mut labels = completion_labels(&items);
    labels.sort_unstable();
    assert_eq!(labels, ["Own", "Picking", "Shipped"]);
    client.shutdown().await;
}

#[tokio::test]
async fn accepting_a_shadowed_field_keeps_the_owner_when_the_next_argument_is_typed() {
    let (_project, mut client) = start(false).await;
    let table = SALES
        .replace("50111 \"First Ledger\"", "50118 \"Other Ledger\"")
        .replace("\"Rate Format\"", "Status");
    let method = METHOD
        .replace(
            "EntryDate: Date)",
            "EntryDate: Date; Status: Date; Other: Record \"Other Ledger\"; Rows: array[2] of Record \"Other Ledger\")",
        )
        .replace(
            "    local procedure Validate",
            r#"    local procedure ReadRow(): Record "Other Ledger"
    begin
        exit(Rec);
    end;

    local procedure SelectMode(Mode: Option Manual,,"Post Now")
    begin
    end;

    local procedure Validate"#,
        );
    let source = format!("{}\n{method}", table.trim_end().strip_suffix('}').unwrap());
    let mut line = CallLine::open(&mut client, &source).await;
    for (before, prefix, label, expected) in [
        ("SetRange(", r#""St""#, "Status", "Rec.Status"),
        (
            "SetRange(Rec.Status, ",
            r#""be""#,
            "begin",
            r#"Rec.Status::"begin""#,
        ),
        (
            "Rec. /* posting */ SetRange(Status, ",
            "Am",
            "Amount",
            "Rec.Status::Amount",
        ),
        ("Other.SetRange(Other.", "St", "Status", "Status"),
        (
            "Other.SetRange(Other.Status, ",
            "Am",
            "Amount",
            "Other.Status::Amount",
        ),
        ("SelectMode(", r#""Po""#, "Post Now", "2"),
        ("Rows[1].Status := ", r#""be""#, "begin", "3"),
        (
            "Rows[1].Status := ReadRow().Status::",
            r#""A:""#,
            "A::B",
            r#""A::B""#,
        ),
    ] {
        line.accept_value(before, prefix, label, expected).await;
    }
    for call in [
        "Other.SetRange(Rec.St|)",
        "xRec.Validate(Rec.St|)",
        "with Other do SetRange(Rec.St|)",
    ] {
        let (items, _) = line.type_call(call).await;
        assert!(items.is_empty(), "{call} {:?}", completion_labels(&items));
    }
    client.shutdown().await;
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
