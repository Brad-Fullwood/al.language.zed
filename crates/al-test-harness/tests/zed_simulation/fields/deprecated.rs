//! A method is deprecated per overload. A field and an enum value may be
//! offered through several different completion paths at the same time.
use super::{at, fs, json, manifest, Duration, FILE};
use al_test_harness::LspClient;
use serde_json::Value;

const MODEL_FILE: &str = "Dispatch.Table.al";
const MODEL: &str = r#"enum 50181 "Dispatch State"
{
    Extensible = true;
    value(0; Ready) { }
    value(1; "Old Plan") { ObsoleteState = Pending; ObsoleteReason = 'Use Ready.'; ObsoleteTag = '23.0'; }
}

table 50181 "Dispatch Log"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Confirmed; Boolean) { }
        field(3; Legacy; Boolean) { ObsoleteState = Pending; ObsoleteReason = 'Use Confirmed.'; ObsoleteTag = '23.0'; }
        field(4; Deleted; Boolean) { ObsoleteState = Removed; ObsoleteReason = 'Use Confirmed.'; ObsoleteTag = '23.0'; }
        field(5; Status; Enum "Dispatch State") { }
    }
    keys { key(PK; Code) { Clustered = true; } }

    [Obsolete('Replaced by IsCurrent.', '23.0')]
    procedure IsLegacy(): Boolean
    begin
        exit(false);
    end;

    [Obsolete('Use decimal.', '23.0')]
    procedure CheckQty(Qty: Integer): Boolean
    begin
        exit(true);
    end;

    procedure CheckQty(Qty: Decimal): Boolean
    begin
        exit(true);
    end;

    procedure IsCurrent(): Boolean
    begin
        exit(true);
    end;

    [Obsolete('Use the overload with a record.', '23.0')]
    procedure IsActive(KeyValue: Code[20]): Boolean
    begin
        exit(false);
    end;

    procedure IsActive(Item: Record "Dispatch Log"): Boolean
    begin
        exit(Item.Confirmed);
    end;
}

table 50182 "Dispatch Archive"
{
    ObsoleteState = Pending;
    ObsoleteReason = 'Use Dispatch Log.';
    ObsoleteTag = '23.0';
    fields { field(1; Code; Code[20]) { } }
    keys { key(PK; Code) { Clustered = true; } }
}"#;
const CALLER: &str = r#"codeunit 50180 "Dispatch Gates"
{
    procedure Check()
    var
        Shipments: Record "Dispatch Log";
        Flag: Boolean;
        CountRows: Integer;
        Total: Decimal;
    begin
        Shipments.Validate(Confirmed, Flag);
        Shipments.TestField(Legacy, Flag);
        Flag := Shipments.Legacy;
        Flag := Shipments.IsActive(Shipments.Code);
        Flag := Shipments.IsActive(Shipments);
        Shipments.Status := Shipments.Status::Ready;
        Shipments.Validate(Status, Shipments.Status::Ready);
        Flag := LegacyFlag();
        CheckLocal(CountRows);
        CheckLocal(Total);
        Flag := Shipments.CheckQty(CountRows);
        Flag := Shipments.CheckQty(Total);
        Shipments.IsActive(Shipments.Code);
        Shipments.Status := Enum::"Dispatch State"::"Old Plan";
    end;

    [Obsolete('Use decimal.', '23.0')]
    local procedure CheckLocal(Qty: Integer)
    begin
    end;

    local procedure CheckLocal(Qty: Decimal)
    begin
    end;

    [Obsolete('Use Check instead.', '23.0')]
    local procedure LegacyFlag(): Boolean
    begin
        exit(false);
    end;
}
page 50183 "Dispatch List"
{
    PageType = List;
    SourceTable = "Dispatch Log";
}"#;

fn prepare_package(root: &std::path::Path, app: &mut Value) {
    let packages = root.join(".alpackages");
    fs::create_dir(&packages).unwrap();
    let id = "1538b674-e82e-4079-bdde-855dee76c699";
    let pending = json!([{"Name":"ObsoleteState","Value":"Pending"}]);
    let removed = json!([{"Name":"ObsoleteState","Value":"Removed"}]);
    let obsolete =
        json!([{"Name":"Obsolete","Arguments":[{"Value":"Replaced."},{"Value":"23.0"}]}]);
    let row = json!({"Name":"Record","Subtype":{"Name":"Dispatch Log","Id":50181}});
    let code = json!({"Name":"Code[20]"});
    let boolean = json!({"Name":"Boolean"});
    let symbols = json!({
        "Tables":[
            {"Id":50181,"Name":"Dispatch Log",
             "Fields":[
                 {"Id":1,"Name":"Code","TypeDefinition":code},
                 {"Id":2,"Name":"Confirmed","TypeDefinition":boolean},
                 {"Id":3,"Name":"Legacy","TypeDefinition":boolean,"Properties":pending},
                 {"Id":4,"Name":"Deleted","TypeDefinition":boolean,"Properties":removed},
                 {"Id":5,"Name":"Status","TypeDefinition":{"Name":"Enum","Subtype":{"Name":"Dispatch State","Id":50181}}}
             ],
             "Methods":[
                 {"Name":"IsLegacy","Attributes":obsolete,"ReturnTypeDefinition":boolean},
                 {"Name":"CheckQty","Attributes":obsolete,"ReturnTypeDefinition":boolean,
                  "Parameters":[{"Name":"Qty","TypeDefinition":{"Name":"Integer"}}]},
                 {"Name":"CheckQty","ReturnTypeDefinition":boolean,
                  "Parameters":[{"Name":"Qty","TypeDefinition":{"Name":"Decimal"}}]},
                 {"Name":"IsCurrent","ReturnTypeDefinition":boolean},
                 {"Name":"IsActive","Attributes":obsolete,"ReturnTypeDefinition":boolean,
                  "Parameters":[{"Name":"KeyValue","TypeDefinition":code}]},
                 {"Name":"IsActive","ReturnTypeDefinition":boolean,"Parameters":[{"Name":"Item","TypeDefinition":row}]}
             ]},
            {"Id":50182,"Name":"Dispatch Archive","Properties":pending}
        ],
        "EnumTypes":[{"Id":50181,"Name":"Dispatch State","Values":[
            {"Name":"Ready"},{"Ordinal":1,"Name":"Old Plan","Properties":pending}
        ]}]
    });
    let bytes =
        super::super::symbol_package::symbol_package_with_source(id, "Dispatch", symbols, &[]);
    fs::write(packages.join("Tests_Dispatch_1.0.0.0.app"), bytes).unwrap();
    app["dependencies"] =
        json!([{"id":id,"publisher":"Tests","name":"Dispatch","version":"1.0.0.0"}]);
}

async fn menu(client: &mut LspClient, mark: &str) -> Vec<Value> {
    let (row, col) = at(CALLER, mark);
    client.completion(FILE, row, col).await
}

fn expect(items: &[Value], name: &str, pending: bool, mark: &str) {
    let mut found = items.iter().filter(|item| item["label"] == name);
    let item = found
        .next()
        .unwrap_or_else(|| panic!("{mark} missing {name}"));
    assert!(found.next().is_none(), "{mark} repeated {name}");
    assert_eq!(item["tags"] == json!([1]), pending, "{mark} {item}");
}

async fn check(client: &mut LspClient, pending: bool) {
    for mark in [
        r#"Record |"Dispatch Log""#,
        r#"SourceTable = |"Dispatch Log""#,
    ] {
        let items = menu(client, mark).await;
        expect(&items, "Dispatch Log", false, mark);
        expect(&items, "Dispatch Archive", pending, mark);
    }
    for mark in [
        "Shipments.|Status := Shipments",
        "Flag := Shipments.|Legacy",
        "Validate(|Confirmed, Flag)",
        "TestField(|Legacy, Flag)",
    ] {
        let items = menu(client, mark).await;
        expect(&items, "Confirmed", false, mark);
        expect(&items, "Legacy", pending, mark);
        assert!(
            !items.iter().any(|item| item["label"] == "Deleted"),
            "{mark} removed field"
        );
        if mark.starts_with("Flag := Shipments.") {
            // Without parentheses the user can still supply either argument.
            expect(&items, "IsActive", false, mark);
            expect(&items, "CheckQty", false, mark);
            expect(&items, "IsCurrent", false, mark);
            expect(&items, "IsLegacy", pending, mark);
        }
    }
    let mark = "Shipments.Status::|Ready";
    let items = menu(client, mark).await;
    expect(&items, "Ready", false, mark);
    expect(&items, "Old Plan", pending, mark);

    // Delete the old expression, accept the tagged value and restore the
    // original line. The edit must replace only the typed prefix.
    for (initial, before) in [
        (
            "Shipments.Status := Shipments.Status::Ready",
            "Shipments.Status := ",
        ),
        (
            "Shipments.Validate(Status, Shipments.Status::Ready)",
            "Shipments.Validate(Status, ",
        ),
    ] {
        let mut line = super::arguments::CallLine::at(client, CALLER, initial);
        let (items, _) = line
            .accept_value(
                before,
                "Ol",
                "Old Plan",
                r#"Enum::"Dispatch State"::"Old Plan""#,
            )
            .await;
        expect(&items, "Ready", false, before);
        expect(&items, "Old Plan", pending, before);
        line.replace(initial).await;
    }
    for (mark, deprecated) in [
        ("Is|Active(Shipments.Code)", pending),
        ("Is|Active(Shipments)", false),
        ("        Shipments.Is|Active(Shipments.Code)", pending),
    ] {
        expect(&menu(client, mark).await, "IsActive", deprecated, mark);
    }
    // alc 18.1 warns for Integer even though Decimal also accepts it.
    for (mark, deprecated) in [
        ("Check|Qty(CountRows)", pending),
        ("Check|Qty(Total)", false),
    ] {
        expect(&menu(client, mark).await, "CheckQty", deprecated, mark);
    }
    // An unresolved argument must not put a warning on the whole group.
    let unknown = CALLER.replace("CheckQty(Total)", "CheckQty(UnknownQty)");
    client.change_file_no_wait(FILE, &unknown).await;
    let (row, col) = at(&unknown, "Check|Qty(UnknownQty)");
    expect(
        &client.completion(FILE, row, col).await,
        "CheckQty",
        false,
        "unknown argument",
    );
    client.change_file_no_wait(FILE, CALLER).await;
    for (mark, deprecated) in [
        ("Check|Local(CountRows)", true),
        ("Check|Local(Total)", false),
    ] {
        expect(&menu(client, mark).await, "CheckLocal", deprecated, mark);
    }
    // A local attribute in the caller is unaffected by the provider edit.
    for mark in ["Flag := Leg|acyFlag()", "|Flag := LegacyFlag()"] {
        expect(&menu(client, mark).await, "LegacyFlag", true, mark);
    }
}

async fn open(packaged: bool) -> (tempfile::TempDir, LspClient) {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let mut app = manifest();
    if packaged {
        prepare_package(root, &mut app);
    } else {
        fs::write(root.join(MODEL_FILE), MODEL).unwrap();
    }
    fs::write(root.join("app.json"), app.to_string()).unwrap();
    fs::write(root.join(FILE), "").unwrap();
    let mut client = LspClient::spawn_zed(root, json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, CALLER).await;
    if !packaged {
        client.open_file_no_wait(MODEL_FILE, MODEL).await;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let items = menu(&mut client, "Flag := Shipments.|Legacy").await;
            if items.iter().any(|item| item["label"] == "Confirmed") {
                break;
            }
            client.next_notification(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("dispatch symbols");
    (project, client)
}

#[tokio::test]
async fn package_tags_follow_the_selected_overload_and_the_field_owner() {
    let (_project, mut client) = open(true).await;
    check(&mut client, true).await;
    client.shutdown().await;
}

#[tokio::test]
async fn editing_and_discarding_obsolete_declarations_refreshes_the_callers_menu() {
    let (project, mut client) = open(false).await;
    check(&mut client, true).await;
    let active = MODEL
        .replace("ObsoleteState = Pending", "ObsoleteState = No")
        .replace("[Obsolete(", "// [Obsolete(");
    client.change_file_no_wait(MODEL_FILE, &active).await;
    check(&mut client, false).await;
    client.close_file(MODEL_FILE).await;
    check(&mut client, true).await;
    assert_eq!(
        fs::read_to_string(project.path().join(MODEL_FILE)).unwrap(),
        MODEL
    );
    client.shutdown().await;
}
