//! An open tab, workspace search and the manifest must agree before the
//! first keystroke after a settings change.

use al_test_harness::{symbol_names, LspClient};
use serde_json::json;
use std::{fs, path::Path, time::Duration};

const FILE: &str = "Feature Switch.Codeunit.al";
const SOURCE: &str = r#"codeunit 50100 "Feature Switch"
{
    procedure RunStep()
    var
        Ready: Boolean;
        RequestedDate: Date;
    begin
#if FEATURE
        Route(Ready);
#else
        Route(RequestedDate);
#endif
    end;

#if FEATURE
    procedure Route(var IsReady: Boolean)
    begin
    end;

    procedure EnabledPath()
    begin
    end;
#else
    procedure Route(var Schedule: Date)
    begin
    end;

    procedure DisabledPath()
    begin
    end;
#endif
}"#;

fn write_manifest(root: &Path, enabled: bool) {
    let manifest = json!({
        "id": "10000000-1111-2222-3333-123456789abc",
        "name": "Feature Switch", "publisher": "Lab", "version": "1.0.0.0",
        "runtime": "15.0", "idRanges": [{"from": 50100, "to": 50199}],
        "preprocessorSymbols": if enabled { vec!["FEATURE"] } else { vec![] },
    });
    fs::write(root.join("app.json"), manifest.to_string()).unwrap();
}

async fn project() -> (tempfile::TempDir, LspClient) {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), false);
    fs::write(dir.path().join(FILE), SOURCE).unwrap();
    let mut client = LspClient::spawn_zed(dir.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, SOURCE).await;
    (dir, client)
}

async fn assert_path(client: &mut LspClient, expected: &str) {
    // Ask at the opening parenthesis, before typing any prefix.
    let (argument, signature) = if expected == "EnabledPath" {
        ("Ready", "Route(var IsReady: Boolean)")
    } else {
        ("RequestedDate", "Route(var Schedule: Date)")
    };
    let call = format!("Route({argument});");
    let line = SOURCE.lines().position(|s| s.trim() == call).unwrap() as u32;
    let column = "        Route(".len() as u32;
    let items = client.completion(FILE, line, column).await;
    let labels: Vec<_> = items.iter().map(|i| i["label"].as_str().unwrap()).collect();
    assert_eq!(labels, [argument], "writable argument choices");
    let help = client.signature_help(FILE, line, column).await.unwrap();
    assert_eq!(help["signatures"].as_array().unwrap().len(), 1);
    assert_eq!(help["signatures"][0]["label"], signature);
    assert_eq!(help["activeParameter"], 0);

    // A wrong cached branch can still find a declaration called Route.
    // Its exact name range, and the one-reference lens, must move together.
    let declaration = format!("procedure {signature}");
    let declaration = SOURCE
        .lines()
        .position(|s| s.trim() == declaration)
        .unwrap();
    let target = json!({
        "start": {"line":declaration, "character":14},
        "end": {"line":declaration, "character":19}
    });
    let links = client.definition(FILE, line, column - 2).await.unwrap();
    assert_eq!(links.as_array().unwrap().len(), 1, "{links}");
    assert_eq!(links[0]["targetUri"], client.file_uri(FILE));
    assert_eq!(links[0]["targetSelectionRange"], target);
    let lenses = client.code_lens(FILE).await;
    let references: Vec<_> = lenses
        .iter()
        .filter(|lens| lens["command"]["title"] == "1 reference")
        .map(|lens| &lens["range"])
        .collect();
    assert_eq!(references, [&target], "{lenses:?}");

    let workspace = client.workspace_symbol("Path").await;
    let outline = client.document_symbols(FILE).await;
    assert_eq!(symbol_names(&workspace), [expected], "workspace search");
    let paths: Vec<_> = symbol_names(&outline)
        .into_iter()
        .filter(|name| name.ends_with("Path"))
        .collect();
    assert_eq!(paths, [expected], "open tab");
}

async fn reindex(client: &mut LspClient) {
    client
        .raw_request(
            "workspace/executeCommand",
            json!({"command":"al.reindex","arguments":[]}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some((method, params)) = client.next_notification(Duration::from_secs(30)).await {
            if method == "window/showMessage" {
                let msg = params["message"].as_str().unwrap();
                assert!(!msg.starts_with("Workspace reindex failed"), "{msg}");
                if msg == "Workspace reindex complete" {
                    return;
                }
            }
        }
        panic!("missing reindex completion");
    })
    .await
    .expect("reindex did not finish");
}

#[tokio::test]
async fn reopen_at_version_zero_immediately_uses_the_new_buffer() {
    let (dir, mut client) = project().await;
    assert_path(&mut client, "DisabledPath").await;
    let overlay = SOURCE.replace("#if FEATURE", "#if not FEATURE");
    for (text, expected) in [
        (overlay.as_str(), "EnabledPath"),
        (SOURCE, "DisabledPath"),
        (overlay.as_str(), "EnabledPath"),
    ] {
        // No diagnostics wait between closing, reopening and completing.
        client.close_file(FILE).await;
        assert_eq!(client.open_file_no_wait(FILE, text).await, 0);
        assert_path(&mut client, expected).await;
    }
    assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), SOURCE);
    client.shutdown().await;
}

#[tokio::test]
async fn reindex_switches_the_open_tab_and_keeps_unsaved_edits() {
    let (dir, mut client) = project().await;
    assert_path(&mut client, "DisabledPath").await;
    write_manifest(dir.path(), true);
    reindex(&mut client).await;
    assert_path(&mut client, "EnabledPath").await;

    let edited = SOURCE.replace("DisabledPath", "EditedPath");
    client.change_file_no_wait(FILE, &edited).await;
    write_manifest(dir.path(), false);
    reindex(&mut client).await;
    assert_path(&mut client, "EditedPath").await;
    assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), SOURCE);
    client.shutdown().await;
}

async fn save_manifest(client: &mut LspClient, root: &Path, enabled: bool, expected: &str) {
    write_manifest(root, enabled);
    client.files_changed_on_disk(&[("app.json", 2)]).await;
    // The watcher can publish after a request sent immediately after the save.
    // Require the new branch to be visible without first editing the AL file.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if symbol_names(&client.workspace_symbol("Path").await) == [expected] {
                break;
            }
            client.next_notification(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("workspace search never switched to {expected} after save"));
    assert_path(client, expected).await;
}

#[tokio::test]
async fn saving_the_manifest_switches_the_tab_without_a_manual_reindex() {
    let (dir, mut client) = project().await;
    assert_path(&mut client, "DisabledPath").await;
    save_manifest(&mut client, dir.path(), true, "EnabledPath").await;
    client
        .change_file_no_wait(FILE, &SOURCE.replace("DisabledPath", "EditedPath"))
        .await;
    save_manifest(&mut client, dir.path(), false, "EditedPath").await;
    save_manifest(&mut client, dir.path(), true, "EnabledPath").await;
    assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), SOURCE);
    client.shutdown().await;
}
