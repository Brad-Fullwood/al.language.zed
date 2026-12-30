//! Switch the caller's target without closing its unsaved buffer.
use super::{at, fs, json, start, Duration, FILE};
use al_test_harness::{completion_labels, hover_content, LspClient};

const SOURCE: &str = r#"codeunit 50120 "Select an attachment"
{
    procedure Pick(Client: HttpClient)
    begin
        File.Exists('orders.txt');
        File.Download('orders.txt', 'Pick', '', '', FileName);
        Client.UseDefaultNetworkWindowsAuthentication();
        File.UploadIntoStream('Pick', '', '', FileName, Content);
    end;
    var
        FileName: Text;
        Content: InStream;
}"#;

async fn has_method(client: &mut LspClient, receiver: &str, name: &str) -> bool {
    let (row, col) = at(SOURCE, &format!("{receiver}.|{name}"));
    let items = client.completion(FILE, row, col).await;
    completion_labels(&items).contains(&name)
}

async fn check_method(client: &mut LspClient, receiver: &str, name: &str, visible: bool) {
    let (row, col) = at(SOURCE, &format!("{receiver}.{name}(|"));
    let sig = client.signature_help(FILE, row, col).await;
    assert_eq!(sig.is_some(), visible, "tip for {name} {sig:?}");
    let reply = client.hover(FILE, row, col - 2).await;
    let has_hover = reply
        .as_ref()
        .and_then(hover_content)
        .is_some_and(|info| info.contains(name));
    assert_eq!(has_hover, visible, "hover for {name} {reply:?}");
    assert_eq!(
        has_method(client, receiver, name).await,
        visible,
        "menu for {name}"
    );
}

#[tokio::test]
async fn changing_target_updates_static_and_instance_methods_in_open_tabs() {
    let (project, mut client) = start(false).await;
    let app = project.path().join("app.json");
    let mut manifest = super::manifest();
    client.change_file_no_wait(FILE, SOURCE).await;
    for target in ["Cloud", "OnPrem", "Cloud"] {
        let on_prem = target == "OnPrem";
        if manifest["target"] != target {
            manifest["target"] = json!(target);
            fs::write(&app, manifest.to_string()).unwrap();
            client.files_changed_on_disk(&[("app.json", 2)]).await;
        }
        check_method(&mut client, "File", "UploadIntoStream", true).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while has_method(&mut client, "File", "Exists").await != on_prem {
                client.next_notification(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("File.Exists did not follow target {target}"));
        check_method(&mut client, "File", "Exists", on_prem).await;
        check_method(&mut client, "File", "Download", on_prem).await;
        check_method(
            &mut client,
            "Client",
            "UseDefaultNetworkWindowsAuthentication",
            on_prem,
        )
        .await;
    }
    client.shutdown().await;
}

const BARE: &str = r#"codeunit 50121 "Reserve posting slot"
{
    EventSubscriberInstance = Manual;
    procedure Pick()
    begin
        LockTimeout(false);
        BindSubscription(this);
        UnbindSubscription(this);
        SetPath(ApplicationPath());
        SetPath(Format(0));
    end;
    local procedure SetPath(Value: Text)
    begin
    end;
}"#;

#[tokio::test]
async fn bare_functions_follow_the_same_target_in_menus_hovers_and_arguments() {
    let (project, mut client) = start(false).await;
    let app = project.path().join("app.json");
    let mut manifest = super::manifest();
    client.change_file_no_wait(FILE, BARE).await;
    let (line, col) = at(BARE, "|LockTimeout(false)");
    for target in ["Cloud", "OnPrem", "Cloud"] {
        let on_prem = target == "OnPrem";
        manifest["target"] = json!(target);
        fs::write(&app, manifest.to_string()).unwrap();
        client.files_changed_on_disk(&[("app.json", 2)]).await;
        let menu = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let items = client.completion(FILE, line, col).await;
                if completion_labels(&items).contains(&"ApplicationPath") == on_prem {
                    break items;
                }
                client.next_notification(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("ApplicationPath did not follow target {target}"));
        let labels = completion_labels(&menu);
        for invalid in ["FromInteger", "RunModal", "FieldNo", "Sqrt"] {
            assert!(
                !labels.contains(&invalid),
                "{invalid} is not a global function"
            );
        }
        for (name, expected) in [
            ("BindSubscription", true),
            ("UnbindSubscription", true),
            ("LockTimeout", true),
            ("ApplicationPath", on_prem),
        ] {
            assert_eq!(
                labels.iter().filter(|&&item| item == name).count(),
                usize::from(expected),
                "{target} menu {name}"
            );
            let (row, col) = at(BARE, &format!("{name}(|"));
            let sig = client.signature_help(FILE, row, col).await;
            assert_eq!(sig.is_some(), expected, "{target} signature {name} {sig:?}");
            let hover = client.hover(FILE, row, col - 2).await;
            assert_eq!(
                hover
                    .as_ref()
                    .and_then(hover_content)
                    .is_some_and(|h| h.contains(name)),
                expected,
                "{target} hover {name} {hover:?}"
            );
        }
        let (row, col) = at(BARE, "SetPath(|ApplicationPath()");
        let items = client.completion(FILE, row, col).await;
        let values = completion_labels(&items);
        assert_eq!(
            values.contains(&"ApplicationPath"),
            on_prem,
            "{target} argument"
        );
        assert!(values.contains(&"UserId") && !values.contains(&"LockTimeout"));
        assert!(!values.contains(&"Format"), "{target} empty call");
        let (row, col) = at(BARE, "SetPath(Fo|rmat(0)");
        let items = client.completion(FILE, row, col).await;
        assert!(
            completion_labels(&items).contains(&"Format"),
            "{target} with arguments"
        );
        let (row, col) = at(BARE, "LockTimeout(|false)");
        let choices = client.completion(FILE, row, col).await;
        let mut values = completion_labels(&choices);
        values.sort_unstable();
        assert_eq!(values, ["false", "true"], "boolean argument");
    }
    client.shutdown().await;
}

/// Codeunit.Run (static) and a particular codeunit's Run do not share
/// a parameter list. Changing TableNo affects both the hint and the menu.
#[tokio::test]
async fn run_follows_the_instances_table_no_in_an_unsaved_tab() {
    const SAMPLE: &str = r#"codeunit 50158 "Verify Shipment"
{
    // table binding
    procedure Verify()
    var
        EmptyTask: Codeunit "Empty Ledger Task";
        Reader: Codeunit "First Ledger Reader";
        Ledger: Record "First Ledger";
        Allowed: Boolean;
    begin
        Allowed := this.Run();
        Allowed := EmptyTask.Run();
        Allowed := Reader.Run();
        Allowed := Reader.Run(Ledger);
        Allowed := EmptyTask.Run(Ledger);
        Allowed := this.Run(Ledger);
        Allowed := Reader.Run(Allowed);
    end;
}"#;
    let (_project, mut client) = start(true).await;
    for table in [false, true, false] {
        let source = SAMPLE.replace(
            "// table binding",
            if table {
                r#"TableNo = "First Ledger";"#
            } else {
                ""
            },
        );
        client.change_file_no_wait(FILE, &source).await;
        for (receiver, requires_record) in [("EmptyTask", false), ("Reader", true), ("this", table)]
        {
            let (line, col) = at(&source, &format!("Allowed := {receiver}.|Run()"));
            let items = client.completion(FILE, line, col).await;
            let labels = completion_labels(&items);
            assert_eq!(
                labels.contains(&"Run"),
                !requires_record,
                "{receiver} {table} {labels:?}"
            );
            let (line, col) = at(&source, &format!("Allowed := {receiver}.R|un(Ledger)"));
            let retained = client.completion(FILE, line, col).await;
            assert_eq!(
                completion_labels(&retained).contains(&"Run"),
                requires_record,
                "{receiver} {table} with existing record"
            );
            let (line, col) = at(&source, &format!("Allowed := {receiver}.Run(|)"));
            let arguments = client.completion(FILE, line, col).await;
            let names = completion_labels(&arguments);
            assert_eq!(
                names.contains(&"Ledger"),
                requires_record,
                "{receiver} {table} {names:?}"
            );
            assert!(!names.contains(&"Allowed"), "{receiver} {table} {names:?}");
            let help = client
                .signature_help(FILE, line, col)
                .await
                .unwrap_or_else(|| panic!("Run signature for {receiver}, table {table}"));
            let signature = &help["signatures"][0];
            assert_eq!(
                signature["parameters"].as_array().map_or(0, Vec::len),
                usize::from(requires_record),
                "{receiver} {table} {signature}"
            );
            if requires_record {
                assert!(
                    signature["label"]
                        .as_str()
                        .is_some_and(|label| label.contains("First Ledger")),
                    "{receiver} {signature}"
                );
            }
        }
        let (line, col) = at(&source, "Allowed := Reader.R|un(Allowed)");
        let wrong = client.completion(FILE, line, col).await;
        assert!(!completion_labels(&wrong).contains(&"Run"), "wrong record");
    }
    client.shutdown().await;
}
