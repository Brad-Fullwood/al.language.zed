//! The same codeunit ships in two different apps. Change the import
//! without saving and exercise the existing call, including its hint.
use super::{find_position, symbol_package::symbol_package_with_source};
use al_test_harness::{completion_labels, definition_uri, hover_content, sig_label, LspClient};
use serde_json::json;
use std::fs;

const FILE: &str = "Queue.Codeunit.al";
const QUEUE: &str = r#"namespace Dispatch.Tasks;
using Dispatch.Live;

codeunit 50111 "Print Queue"
{
    procedure Submit()
    var
        Selected: Codeunit Writer;
        LivePrinter: Codeunit Dispatch.Live.Writer;
        DraftPrinter: Codeunit Dispatch.Draft.Writer;
    begin
        /* 🖨 */ Selected.Issue(3);
        Take(Selected);
    end;

    local procedure Take(var Device: Codeunit Writer)
    begin
    end;
}"#;

fn two_printers(source: Option<&str>) -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let packages = project.path().join(".alpackages");
    fs::create_dir(&packages).unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../editor-e2e/arguments/app.json")).unwrap();
    let mut dependencies = Vec::new();
    for (id, namespace, param) in [(50112, "Live", "Copies"), (50113, "Draft", "Pages")] {
        if source == Some(namespace) {
            let writer = format!(
                r#"namespace Dispatch.{namespace};

codeunit {id} Writer
{{
    procedure Issue({param}: Integer)
    begin
    end;
}}
"#
            );
            fs::write(
                project.path().join(format!("{namespace}.Codeunit.al")),
                writer,
            )
            .unwrap();
            continue;
        }
        let app_id = format!("00000000-0000-0000-0000-{id:012}");
        let name = format!("Printer {namespace}");
        let symbols = json!({
            "Namespaces": [{"Name": "Dispatch", "Namespaces": [{
                "Name": namespace, "Codeunits": [{
                    "Id": id, "Name": "Writer", "Methods": [{
                        "Name": "Issue", "Parameters": [{"Name":param, "TypeDefinition":{"Name":"Integer"}}]
                    }]
                }, {"Id":id+100, "Name":namespace}]
            }]}]
        });
        let package = symbol_package_with_source(&app_id, &name, symbols, &[]);
        fs::write(packages.join(format!("Tests_{name}_1.0.0.0.app")), package).unwrap();
        dependencies
            .push(json!({"id":app_id, "name":name,"publisher":"Tests","version":"1.0.0.0"}));
    }
    manifest["dependencies"] = json!(dependencies);
    manifest["idRanges"] = json!([{"from":50111,"to":50113}]);
    fs::write(project.path().join("app.json"), manifest.to_string()).unwrap();
    fs::write(project.path().join(FILE), QUEUE).unwrap();
    project
}

async fn check_writer(
    client: &mut LspClient,
    namespace: &str,
    param: &str,
    id: u32,
    source: Option<&str>,
) {
    let (line, col) = find_position(QUEUE, "Issue(3)").unwrap();
    let sig = client.signature_help(FILE, line, col + 6).await.unwrap();
    assert_eq!(
        sig["signatures"].as_array().unwrap().len(),
        1,
        "{namespace} {sig}"
    );
    assert_eq!(
        sig_label(&sig),
        Some(format!("Issue({param}: Integer)").as_str())
    );
    let hover = client.hover(FILE, line, col + 1).await.unwrap();
    assert!(
        hover_content(&hover)
            .unwrap()
            .contains(&format!("Issue({param}: Integer)")),
        "{hover}"
    );
    let target = client.definition(FILE, line, col + 1).await.unwrap();
    let file = if source == Some(namespace) {
        format!("{namespace}.Codeunit.al")
    } else {
        format!("Codeunit_{id}_Writer")
    };
    assert!(
        definition_uri(&target).unwrap().contains(&file),
        "{namespace} {target}"
    );
    let members = client.completion(FILE, line, col).await;
    let issues = members
        .iter()
        .filter(|item| {
            item["label"]
                .as_str()
                .is_some_and(|name| name.starts_with("Issue"))
        })
        .collect::<Vec<_>>();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains(param)),
        "{issues:?}"
    );
    let hints = client.inlay_hints(FILE, line, line + 1).await;
    assert!(
        hints.iter().any(|hint| hint["label"] == format!("{param}:")
            && hint["position"] == json!({"line":line,"character":col+6})),
        "{namespace} {hints:?}"
    );
    let (row, start) = find_position(QUEUE, "Take(Selected)").unwrap();
    let menu = client.completion(FILE, row, start + 5).await;
    let mut labels = completion_labels(&menu);
    labels.sort_unstable();
    let mut expected = vec![format!("{namespace}Printer"), "Selected".to_owned()];
    expected.sort_unstable();
    assert_eq!(labels, expected);
}

#[tokio::test]
async fn switching_imports_rebinds_the_same_call_across_editor_features() {
    exercise_import_switch(None).await;
}

#[tokio::test]
async fn a_workspace_method_and_packaged_method_follow_the_same_import_rules() {
    exercise_import_switch(Some("Live")).await;
    exercise_import_switch(Some("Draft")).await;
}

async fn exercise_import_switch(source: Option<&str>) {
    let project = two_printers(source);
    let mut client = LspClient::spawn_zed(project.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, QUEUE).await;
    check_writer(&mut client, "Live", "Copies", 50112, source).await;
    let (line, col) = find_position(QUEUE, "Live;").unwrap();
    client
        .change_range_no_wait(FILE, (line, col)..(line, col + 4), "Draft")
        .await;
    check_writer(&mut client, "Draft", "Pages", 50113, source).await;
    client.close_file(FILE).await;
    client.open_file_no_wait(FILE, QUEUE).await;
    check_writer(&mut client, "Live", "Copies", 50112, source).await;
    client.shutdown().await;
}

async fn assert_declared_object(client: &mut LspClient, token: &str, part: &str, id: Option<u32>) {
    let (line, start) = find_position(QUEUE, token).unwrap();
    let col = start + token.rfind(part).unwrap() as u32 + 1;
    let target = client.definition(FILE, line, col).await;
    let hover = client.hover(FILE, line, col).await;
    let uri = target.as_ref().and_then(definition_uri);
    let contents = hover.as_ref().and_then(hover_content);
    if let Some(id) = id {
        assert!(
            uri.is_some_and(|path| path.contains(&format!("Codeunit_{id}_Writer"))),
            "{token} {target:?}"
        );
        assert!(
            contents.is_some_and(|text| text.contains(&format!("Codeunit {id} "))),
            "{token} {hover:?}"
        );
    } else {
        assert!(
            uri.is_none() && contents.is_none(),
            "{part} in {token} {target:?} {hover:?}"
        );
    }
}

#[tokio::test]
async fn navigation_on_declared_types_obeys_qualification_and_the_open_imports() {
    let project = two_printers(None);
    let mut client = LspClient::spawn_zed(project.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, QUEUE).await;
    let (line, col) = find_position(QUEUE, "Live;").unwrap();
    let mut len = 4;
    for (imports, selected) in [
        ("Live", Some(50112)),
        ("Draft", Some(50113)),
        ("Draft; using Dispatch.Live", None),
    ] {
        if imports != "Live" {
            client
                .change_range_no_wait(FILE, (line, col)..(line, col + len), imports)
                .await;
            len = imports.len() as u32;
        }
        assert_declared_object(
            &mut client,
            "Codeunit Dispatch.Live.Writer",
            "Writer",
            Some(50112),
        )
        .await;
        assert_declared_object(
            &mut client,
            "Codeunit Dispatch.Draft.Writer",
            "Writer",
            Some(50113),
        )
        .await;
        assert_declared_object(&mut client, "Codeunit Writer", "Writer", selected).await;
        // A namespace component can share its name with another object.
        assert_declared_object(&mut client, "Codeunit Dispatch.Live.Writer", "Live", None).await;
    }
    client.shutdown().await;
}
