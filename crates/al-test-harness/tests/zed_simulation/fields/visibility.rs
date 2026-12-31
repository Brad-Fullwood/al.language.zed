//! Change a manifest while an unsaved tab refers to two packages.
//! The base table and its extension grant access independently.
use super::{at, fs, json, manifest, Duration, FILE};
use al_test_harness::{completion_labels, LspClient};
use serde_json::Value;

const BASE: &str = "d233226c-5237-45b6-b01f-02da8ddd56d9";
const ADDON: &str = "cbd37002-fc4c-47b4-93a1-e60fd37b9bc2";
const CLIENT: &str = "ed9c1a3e-9035-44b1-a707-3ad2879bc57c";
const SOURCE: &str = r#"codeunit 50139 "Check Permissions"
{
    procedure Check()
    var
        Route: Record "Route Setup";
        Ready: Boolean;
    begin
        Route.Validate(Available, true);
        Ready := Route.Available;
        Route.CanUse(true);
        Route.TeamCheck(true);
        Route.PrivateCheck(true);
        Route.ProtectedCheck(true);
        Route.ServerCheck(true);
        Route.CheckExtra(true);
    end;
}
page 50140 "Route List"
{
    PageType = List;
    SourceTable = "Route Setup";
}
tableextension 50141 "More Routes" extends "Route Setup"
{
    procedure ApplyRoute()
    var
        Other: Record "Route Setup";
    begin
        Rec.Validate(ProtectedFlag, true);
        xRec.ProtectedCheck(true);
        Other.ProtectedCheck(false);
    end;
}
tableextension 50142 "More Old Routes" extends "Old Setup"
{
    procedure ApplyOldRoute()
    var
        Sibling: Record "Route Setup";
    begin
        Sibling.Validate(Available, true);
        Sibling.ProtectedCheck(false);
    end;
}"#;

fn method(name: &str) -> Value {
    json!({"Name":name,"Parameters":[{"Name":"Allowed","TypeDefinition":{"Name":"Boolean"}}],
           "ReturnTypeDefinition":{"Name":"Boolean"}})
}

fn dependency(
    project: &std::path::Path,
    id: &str,
    name: &str,
    publisher: &str,
    mut symbols: Value,
) -> Value {
    symbols["InternalsVisibleToModules"] =
        json!([{"AppId":CLIENT,"Publisher":publisher,"Name":"Old client name"}]);
    let app = super::super::symbol_package::symbol_package_with_source(id, name, symbols, &[]);
    fs::write(project.join(format!("Tests_{name}_1.0.0.0.app")), app).unwrap();
    json!({"id": id, "name": name, "publisher": "Tests", "version": "1.0.0.0"})
}

fn packages(project: &std::path::Path) -> Value {
    let folder = project.join(".alpackages");
    fs::create_dir(&folder).unwrap();
    let mut team = method("TeamCheck");
    team["IsInternal"] = json!(true);
    let mut private = method("PrivateCheck");
    private["IsLocal"] = json!(true);
    let mut protected = method("ProtectedCheck");
    protected["IsProtected"] = json!(true);
    let mut server = method("ServerCheck");
    server["Attributes"] = json!([{"Name":"Scope","Arguments":[{"Value":"OnPrem"}]}]);
    let routes = dependency(
        &folder,
        BASE,
        "Routes",
        "Carrier",
        json!({
            "Tables":[
                {"Id":50201,"Name":"Route Setup","Fields":[
                    {"Id":1,"Name":"Available","TypeDefinition":{"Name":"Boolean"}},
                    {"Id":2,"Name":"Retiring","TypeDefinition":{"Name":"Boolean"},
                     "Properties":[{"Name":"ObsoleteState","Value":"Pending"}]},
                    {"Id":3,"Name":"Retired","TypeDefinition":{"Name":"Boolean"},
                     "Properties":[{"Name":"ObsoleteState","Value":"Removed"}]},
                    {"Id":4,"Name":"TeamFlag","TypeDefinition":{"Name":"Boolean"},
                     "Properties":[{"Name":"Access","Value":"Internal"}]},
                    {"Id":5,"Name":"ProtectedFlag","TypeDefinition":{"Name":"Boolean"},
                     "Properties":[{"Name":"Access","Value":"Protected"}]},
                    {"Id":6,"Name":"PrivateFlag","TypeDefinition":{"Name":"Boolean"},
                     "Properties":[{"Name":"Access","Value":"Local"}]}
                ],"Methods":[method("CanUse"),team,private,protected,server]},
                {"Id":50202,"Name":"Team Setup","Properties":[{"Name":"Access","Value":"Internal"}]},
                {"Id":50203,"Name":"Old Setup","Properties":[{"Name":"ObsoleteState","Value":"Pending"}]},
                {"Id":50204,"Name":"Retired Setup","Properties":[{"Name":"ObsoleteState","Value":"Removed"}]},
                {"Id":50205,"Name":"Server Setup","Properties":[{"Name":"Scope","Value":"OnPrem"}]}
            ]
        }),
    );
    let mut extra = method("CheckExtra");
    extra["IsInternal"] = json!(true);
    let addon = dependency(
        &folder,
        ADDON,
        "Delivery",
        "Depot",
        json!({
            "TableExtensions":[{"Id":50314,"Name":"Route Additions",
                "TargetObject":"#d233226c523745b6b01f02da8ddd56d9#Route Setup",
                "Fields":[{"Id":50314,"Name":"ExtraFlag","TypeDefinition":{"Name":"Boolean"},
                           "Properties":[{"Name":"Access","Value":"Internal"}]}],
                "Methods":[extra]
            }]
        }),
    );
    json!([routes, addon])
}

async fn menu(client: &mut LspClient, marked: &str) -> Vec<Value> {
    let (row, col) = at(SOURCE, marked);
    client.completion(FILE, row, col).await
}

#[tokio::test]
async fn each_dependency_controls_its_own_internal_members_after_manifest_edits() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let app = root.join("app.json");
    let mut config = manifest();
    config["id"] = json!(CLIENT);
    config["publisher"] = json!("Unlisted");
    config["target"] = json!("Cloud");
    config["dependencies"] = packages(root);
    fs::write(&app, config.to_string()).unwrap();
    fs::write(root.join(FILE), "").unwrap();
    let mut client = LspClient::spawn_zed(root, json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, SOURCE).await;
    for (publisher, target, base, extra) in [
        ("Unlisted", "Cloud", false, false),
        ("cArRiEr", "Cloud", true, false),
        ("Depot", "Cloud", false, true),
        ("Depot", "OnPrem", false, true),
        ("Unlisted", "OnPrem", false, false),
        ("Carrier", "Cloud", true, false),
    ] {
        config["target"] = json!(target);
        config["publisher"] = json!(publisher);
        fs::write(&app, config.to_string()).unwrap();
        client.files_changed_on_disk(&[("app.json", 2)]).await;
        let server = target == "OnPrem";
        let members = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let items = menu(&mut client, "Route.|Validate").await;
                let names = completion_labels(&items);
                if names.contains(&"CanUse")
                    && names.contains(&"TeamCheck") == base
                    && names.contains(&"CheckExtra") == extra
                    && names.contains(&"ServerCheck") == server
                {
                    break items;
                }
                client.next_notification(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("menu did not follow {publisher} {target}"));
        for mark in [
            r#"Route: Record |"Route Setup""#,
            r#"SourceTable = |"Route Setup""#,
        ] {
            let items = menu(&mut client, mark).await;
            let names = completion_labels(&items);
            for (name, visible) in [
                ("Route Setup", true),
                ("Old Setup", true),
                ("Retired Setup", false),
                ("Team Setup", base),
                ("Server Setup", server),
            ] {
                assert_eq!(
                    names.contains(&name),
                    visible,
                    "{mark} {publisher} {target} {name}"
                );
            }
        }
        let labels = completion_labels(&members);
        for (name, visible) in [
            ("CanUse", true),
            ("TeamCheck", base),
            ("ServerCheck", server),
            ("CheckExtra", extra),
            ("ProtectedCheck", false),
            ("PrivateCheck", false),
        ] {
            assert_eq!(
                labels.contains(&name),
                visible,
                "menu {publisher} {target} {name}"
            );
            let (row, col) = at(SOURCE, &format!("Route.{name}(|true)"));
            let help = client.signature_help(FILE, row, col).await;
            assert_eq!(
                help.is_some(),
                visible,
                "signature {publisher} {target} {name} {help:?}"
            );
        }
        for mark in ["Route.Validate(|Available", "Ready := Route.|Available"] {
            let items = menu(&mut client, mark).await;
            let names = completion_labels(&items);
            for (name, visible) in [
                ("Available", true),
                ("Retiring", true),
                ("Retired", false),
                ("TeamFlag", base),
                ("ExtraFlag", extra),
                ("PrivateFlag", false),
                ("ProtectedFlag", false),
            ] {
                assert_eq!(
                    names.contains(&name),
                    visible,
                    "{mark} {publisher} {name} {names:?}"
                );
                assert_eq!(labels.contains(&name), visible, "member {publisher} {name}");
            }
        }
    }
    // Protected access follows the enclosing extension, even when other
    // consumers share the document, publisher or receiver type.
    for (receiver, visible) in [("xRec", true), ("Other", true), ("Sibling", false)] {
        let items = menu(&mut client, &format!("{receiver}.|ProtectedCheck")).await;
        let names = completion_labels(&items);
        assert!(names.contains(&"CanUse"), "{receiver} {names:?}");
        assert!(!names.contains(&"PrivateFlag"), "{receiver}");
        assert!(!names.contains(&"PrivateCheck"), "{receiver}");
        for name in ["ProtectedFlag", "ProtectedCheck"] {
            assert_eq!(names.contains(&name), visible, "{receiver} {name}");
        }
        let (row, col) = at(SOURCE, &format!("{receiver}.ProtectedCheck(|"));
        assert_eq!(
            client.signature_help(FILE, row, col).await.is_some(),
            visible,
            "signature {receiver}"
        );
    }
    for (mark, visible) in [
        ("Rec.Validate(|ProtectedFlag", true),
        ("Sibling.Validate(|Available", false),
    ] {
        let items = menu(&mut client, mark).await;
        let names = completion_labels(&items);
        assert!(names.contains(&"Available"), "{mark} {names:?}");
        assert_eq!(names.contains(&"ProtectedFlag"), visible, "{mark}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn platform_types_supply_values_without_appearing_as_declared_enum_objects() {
    const SOURCE: &str = r#"enum 50147 "Freight Mode"
{
    value(0; Road) {}
    value(1; Air) {}
}
codeunit 50148 "Route Settings"
{
    procedure Configure()
    var
        Scope: DataScope;
        Mode: Enum "Freight Mode";
    begin
        Scope := DataScope::Company;
        Scope := Scope::Company;
        Mode := Enum::"Freight Mode"::Road;
    end;
}"#;
    let (_project, mut client) = super::start(false).await;
    client.change_file_no_wait(FILE, SOURCE).await;
    let runtime = [
        "CommitBehavior",
        "ErrorBehavior",
        "InherentPermissionsScope",
        "WebServiceActionResultCode",
        "SecurityFilter",
        "TestPermissions",
        "TransactionModel",
        "DataScope",
    ];
    for mark in [
        r#"Mode: Enum |"Freight Mode""#,
        r#"Mode := Enum::|"Freight Mode""#,
    ] {
        let (line, col) = at(SOURCE, mark);
        let items = client.completion(FILE, line, col).await;
        let labels = completion_labels(&items);
        assert!(labels.contains(&"Freight Mode"), "{mark} {labels:?}");
        for ty in runtime {
            assert!(!labels.contains(&ty), "{mark} offered {ty}");
        }
    }
    // The platform type itself, and both forms of value lookup, remain valid.
    for (mark, name) in [
        ("Scope: |DataScope", "DataScope"),
        ("Scope := Scope::|Company", "Company"),
        ("DataScope::|Company", "Company"),
        ("\"Freight Mode\"::|Road", "Air"),
    ] {
        let (line, col) = at(SOURCE, mark);
        let items = client.completion(FILE, line, col).await;
        assert!(
            completion_labels(&items).contains(&name),
            "{mark} missing {name}"
        );
    }
    client.shutdown().await;
}
