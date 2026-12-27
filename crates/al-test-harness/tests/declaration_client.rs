//! The declaration golden and the language server must agree on the same
//! procedure, including after an unsaved edit to its name.
use al_test_harness::LspClient;
use serde_json::{json, Value};

const FILE: &str = "ParcelRouter.al";
const ROUTER: &str = include_str!("../../al-lsp/tests/declaration_goldens/ParcelRouter.al");

fn name_range(line: usize, column: usize, name: &str) -> Value {
    json!({
        "start": { "line": line, "character": column },
        "end": { "line": line, "character": column + name.encode_utf16().count() }
    })
}

async fn check_procedure(client: &mut LspClient, name: &str, absent: &str) {
    // The call in RouteParcel and the local declaration in ParcelRouter.al.
    let call = name_range(6, 8, name);
    let declaration = name_range(9, 20, name);
    let uri = client.file_uri(FILE);
    let symbols = client.document_symbols(FILE).await;
    let router = symbols
        .iter()
        .find(|s| s["name"] == "Parcel Router")
        .unwrap();
    let procedures = router["children"].as_array().unwrap();
    assert_eq!(procedures.len(), 2);
    assert_eq!(procedures[0]["name"], "RouteParcel");
    assert_eq!(procedures[1]["name"], name);
    assert_eq!(procedures[1]["selectionRange"], declaration);

    // Both names start with "Che", so prefix filtering cannot hide a stale item.
    let items = client.completion(FILE, 6, 11).await;
    assert!(!items.iter().any(|item| item["label"] == absent));
    let item = items
        .iter()
        .find(|item| item["label"] == name)
        .expect("local completion");
    assert_eq!(item["textEdit"]["range"], call);
    assert_eq!(item["textEdit"]["newText"], name);

    let target = json!({ "uri": uri, "range": declaration });
    let definition = client.definition(FILE, 6, 11).await.expect("call resolves");
    assert_eq!(definition, json!([target]));
    let references = client.references(FILE, 9, 22).await;
    assert_eq!(references.len(), 2);
    assert!(references.contains(&target), "{references:?}");
    assert!(
        references.contains(&json!({ "uri": uri, "range": call })),
        "{references:?}"
    );
}

#[tokio::test]
async fn completion_navigation_and_outline_follow_the_same_procedure() {
    let profile = tempfile::tempdir().unwrap();
    let project = profile.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("app.json"),
        r#"{"id":"bf84424c-4f58-47f9-b42a-e9c5d83dbf66","name":"Parcel Fixture",
            "publisher":"Orchard","version":"1.0.0.0","runtime":"15.0"}"#,
    )
    .unwrap();
    std::fs::write(project.join(FILE), ROUTER).unwrap();

    let home = profile.path().as_os_str();
    let mut client = LspClient::spawn_with_env(
        &project,
        true,
        &[
            ("HOME", home),
            ("XDG_CACHE_HOME", home),
            ("XDG_CONFIG_HOME", home),
            ("XDG_DATA_HOME", home),
            ("XDG_STATE_HOME", home),
            ("PATH", home),
        ],
    )
    .await
    .unwrap();
    client.open_file(FILE, ROUTER).await;
    check_procedure(&mut client, "CheckParcel", "CheckParcelReady").await;
    let edited = ROUTER.replace("CheckParcel", "CheckParcelReady");
    client.change_file(FILE, &edited).await;
    check_procedure(&mut client, "CheckParcelReady", "CheckParcel").await;
    client.shutdown().await;
}
