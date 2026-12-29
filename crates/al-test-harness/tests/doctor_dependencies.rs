//! Doctor sees the editor's indexed siblings, but a CLI task selects one app.
use al_test_harness::{al_explorer_binary, track_project_daemon, LspClient};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn app(id: &str, name: &str) -> Value {
    json!({"id":id,"name":name,"publisher":"Demo","version":"1.0.0.0"})
}

fn cli(dir: &Path, args: &[&str]) -> String {
    let output = Command::new(al_explorer_binary())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn doctor_scopes_siblings_to_the_editor_index() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    let apps = [
        app("aaaaaaaa-aaaa-4000-8000-000000000001", "Sales"),
        app("bbbbbbbb-bbbb-4000-8000-000000000002", "Stock"),
    ];
    for (i, manifest) in apps.iter().enumerate() {
        let root = parent.join(manifest["name"].as_str().unwrap());
        fs::create_dir(&root).unwrap();
        fs::write(root.join("app.json"), manifest.to_string()).unwrap();
        fs::write(
            root.join("Demo.al"),
            format!("codeunit {} Demo{i} {{}}", 50100 + i),
        )
        .unwrap();
    }
    // Discovery follows filesystem order. Make the selected app the consumer.
    let project = al_project::project::find_project(parent).unwrap();
    let mut consumer = apps
        .iter()
        .find(|app| app["id"] == project.app_json.id)
        .unwrap()
        .clone();
    let sibling = apps
        .iter()
        .find(|app| app["id"] != project.app_json.id)
        .unwrap();
    let external = app("cccccccc-cccc-4000-8000-000000000003", "Outside\nLibrary");
    consumer["dependencies"] = json!([sibling, external]);
    fs::write(project.root.join("app.json"), consumer.to_string()).unwrap();

    let mut client = LspClient::spawn(parent).await.unwrap();
    let answer = client
        .execute_command_answering_requests("al.doctor", json!([]))
        .await
        .unwrap();
    let text = fs::read_to_string(answer["path"].as_str().unwrap()).unwrap();
    client.shutdown().await;
    assert!(
        text.contains(r"[!!] Outside\nLibrary")
            && text.contains("Requires >= 1.0.0.0")
            && text.contains("appLocalFolderPaths"),
        "{text}"
    );
    assert!(!text.contains(sibling["id"].as_str().unwrap()), "{text}");

    let error = cli(parent, &["--json", "doctor"]);
    assert!(error.contains("Multiple AL projects"), "{error}");
    track_project_daemon(&project.root);
    let output = cli(&project.root, &["--json", "doctor"]);
    let report: Value = serde_json::from_str(&output).unwrap();
    let issues = &report["project"]["dependencyIssues"];
    assert_eq!(issues[0]["appId"], sibling["id"], "{output}");
    assert_eq!(issues[0]["status"], "missing");
    assert_eq!(issues[1]["appId"], external["id"]);
    let text = cli(&project.root, &["doctor"]);
    assert!(
        text.contains("[warn]")
            && text.contains(r"Outside\nLibrary")
            && text.contains("appLocalFolderPaths"),
        "{text}"
    );
}
