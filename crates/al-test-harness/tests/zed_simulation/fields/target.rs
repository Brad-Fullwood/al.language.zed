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
        assert!(values.contains(&"Format") && !values.contains(&"LockTimeout"));
        let (row, col) = at(BARE, "LockTimeout(|false)");
        let choices = client.completion(FILE, row, col).await;
        let mut values = completion_labels(&choices);
        values.sort_unstable();
        assert_eq!(values, ["false", "true"], "boolean argument");
    }
    client.shutdown().await;
}
