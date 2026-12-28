//! The request following a runtime change must offer only edits the new
//! target accepts. There are no conditional sources or changed AL tabs.

use super::refactors::{
    lookup_page, refactors, AREA, MOVE_TIP, RENDER, TIP_DATA, TIP_PAGE, TIP_TABLE,
};
use al_test_harness::LspClient;
use serde_json::{json, Value};
use std::{fs, time::Duration};

const REPORT: &str = r#"report 50180 "Print Entries"
{
    RDLCLayout = './Entries.rdlc';
    dataset { dataitem(N; Integer) { column(RowNo; Number) { } } }
}"#;
const EVENTS: &str = r#"codeunit 50180 Warehouse
{
    [IntegrationEvent(false, false)]
    local procedure OnPicked()
    begin
    end;
}
codeunit 50181 Observer
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Warehouse, 'OnPicked', '', false, false)]
    local procedure Pick()
    begin
    end;
}"#;
const PROMOTED: &str = r#"page 50180 "Promoted Preview"
{
    PageType = Card;
    actions
    {
        area(Processing)
        {
            action(Preview) { ApplicationArea = All; Promoted = true; }
        }
    }
}"#;

async fn offered(client: &mut LspClient, page: &str) -> Vec<&'static str> {
    let mut available = Vec::new();
    for (file, content, needle, title) in [
        ("Entries.Report.al", REPORT, "RDLCLayout", RENDER),
        (
            "Preview.Page.al",
            PROMOTED,
            "Promoted = true",
            "Convert 'Preview' to actionRef",
        ),
        (TIP_PAGE, page, "Caption =", AREA),
        (
            "Observer.Codeunit.al",
            EVENTS,
            "'OnPicked'",
            "Convert event name to identifier",
        ),
        (TIP_PAGE, page, "ToolTip =", MOVE_TIP),
    ] {
        let uri = client.file_uri(file);
        let actions = refactors(client, &uri, content, needle).await;
        let count = actions.iter().filter(|a| a["title"] == title).count();
        assert!(count <= 1, "duplicate {title} in {actions:?}");
        if count == 1 {
            available.push(title);
        }
    }
    available
}

#[tokio::test]
async fn saving_only_the_runtime_changes_actions_in_open_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let mut app: Value = serde_json::from_str(
        &fs::read_to_string(super::test_project_dir().join("app.json")).unwrap(),
    )
    .unwrap();
    let mut set_runtime = |major: u32| {
        app["runtime"] = json!(format!("{major}.0"));
        fs::write(dir.path().join("app.json"), app.to_string()).unwrap();
    };
    set_runtime(8);
    let page = lookup_page();
    let files = [
        (TIP_PAGE, page.as_str()),
        (TIP_TABLE, TIP_DATA),
        ("Entries.Report.al", REPORT),
        ("Preview.Page.al", PROMOTED),
        ("Observer.Codeunit.al", EVENTS),
    ];
    for (file, content) in files {
        fs::write(dir.path().join(file), content).unwrap();
    }
    let mut client = LspClient::spawn_zed(dir.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    for (file, content) in files {
        client.open_file_no_wait(file, content).await;
    }
    assert_eq!(
        offered(&mut client, &page).await,
        Vec::<&str>::new(),
        "runtime 8"
    );
    let all = [
        RENDER,
        "Convert 'Preview' to actionRef",
        AREA,
        "Convert event name to identifier",
        MOVE_TIP,
    ];
    for (runtime, count) in [(9, 1), (10, 3), (11, 4), (12, 4), (13, 5), (10, 3), (8, 0)] {
        set_runtime(runtime);
        client.files_changed_on_disk(&[("app.json", 2)]).await;
        let mut seen = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                seen = offered(&mut client, &page).await;
                if seen == all[..count] {
                    return;
                }
                client.next_notification(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "runtime {runtime}: expected {:?}, got {seen:?}",
            &all[..count]
        );
    }
    client.shutdown().await;
}
