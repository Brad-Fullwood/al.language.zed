use super::*;
use al_project::project::find_project;
use serde_json::{json, Value};
use std::fs;
use std::io::{Cursor, Write};

const LIB: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const OTHER: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const LOCAL: &str = "cccccccc-0000-4000-8000-000000000003";

fn dependency(id: &str, version: &str) -> Value {
    json!({"id":id,"name":"Library","publisher":"Demo","version":version})
}

fn package(path: &Path, id: &str, version: &str) {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("NavxManifest.xml", options).unwrap();
    write!(
        zip,
        r#"<Package><App Id="{id}" Name="Library" Publisher="Demo" Version="{version}"/></Package>"#
    )
    .unwrap();
    zip.start_file("SymbolReference.json", options).unwrap();
    zip.write_all(b"{}").unwrap();
    let mut data = b"NAVX".to_vec();
    data.resize(40, 0);
    data.extend(zip.finish().unwrap().into_inner());
    fs::write(path, data).unwrap();
}

fn fixture(deps: Vec<Value>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Consumer");
    fs::create_dir_all(root.join("cache")).unwrap();
    fs::create_dir(root.join("extra")).unwrap();
    let mut app = dependency("dddddddd-0000-4000-8000-000000000004", "1.0.0.0");
    app["name"] = json!("Consumer");
    app["dependencies"] = json!(deps);
    app["platform"] = json!("1.0.0.0");
    app["application"] = json!("28.0.0.0");
    fs::write(root.join("app.json"), app.to_string()).unwrap();
    dir
}

fn report(dir: &Path) -> Value {
    let ws = Workspace::new();
    ws.file_index.scan(dir).unwrap();
    let mut project = find_project(&dir.join("Consumer")).unwrap();
    let mut config = ws.config.try_write().unwrap();
    config.package_cache_path = Some("cache".into());
    config.app_local_folder_paths = vec!["extra".into()];
    project.apply_symbol_settings(&config).unwrap();
    drop(config);
    *ws.project.try_write().unwrap() = Some(project);
    serde_json::to_value(doctor(&ws)).unwrap()["project"].clone()
}

#[test]
fn doctor_checks_selected_manifests_in_declaration_order() {
    let dir = fixture(vec![
        dependency(OTHER, "1.0.0.0"),
        dependency(LOCAL, "2.0.0.0"),
        dependency(LIB, "2.10.0.0"),
    ]);
    let root = dir.path();
    fs::create_dir(root.join("Sibling")).unwrap();
    fs::write(
        root.join("Sibling/app.json"),
        dependency(LOCAL, "3.0.0.0").to_string(),
    )
    .unwrap();
    fs::write(root.join("Sibling/Lib.al"), "codeunit 50100 Library {}").unwrap();
    package(
        &root.join("Consumer/cache/Demo_Library_99.0.0.0.app"),
        &LIB.to_uppercase(),
        "2.9.0.0",
    );
    let project = report(root);
    assert_eq!(project["packages"], 1);
    let issues = &project["dependencyIssues"];
    assert_eq!(issues[0]["appId"], OTHER);
    assert_eq!(issues[0]["status"], "missing");
    assert_eq!(issues[1]["appId"], LIB);
    assert_eq!(issues[1]["status"], "incompatible");
    assert_eq!(issues[1]["requiredVersion"], "2.10.0.0");
    assert_eq!(issues[1]["availableVersions"], json!(["2.9.0.0"]));
    assert_eq!(issues.as_array().unwrap().len(), 2);
    package(&root.join("Consumer/extra/unrelated.app"), LIB, "2.10.0.0");
    package(&root.join("Consumer/cache/other.app"), OTHER, "1.0.0.0");
    assert!(report(root).get("dependencyIssues").is_none());
    package(&root.join("Consumer/cache/duplicate.app"), LIB, "2.10.0.0");
    assert_eq!(report(root)["dependencyIssues"][0]["status"], "ambiguous");
}

#[test]
fn doctor_does_not_guess_unknown_metadata() {
    let dir = fixture(vec![
        dependency(LIB, "1.0.0.0"),
        dependency(OTHER, "preview"),
        dependency(LOCAL, "2.0.0.0"),
    ]);
    let root = dir.path();
    package(&root.join("Consumer/cache/bad.app"), LIB, "unknown");
    fs::write(
        root.join("Consumer/cache/broken.app"),
        b"private parser input",
    )
    .unwrap();
    let issues = report(root)["dependencyIssues"].clone();
    assert_eq!(issues[0]["status"], "unresolved");
    assert_eq!(issues[1]["status"], "unresolved");
    assert_eq!(issues[2]["status"], "unresolved");
    assert!(issues[2]["advice"].as_str().unwrap().contains("broken.app"));
    assert!(!issues.to_string().contains("private parser input"));
}

#[test]
fn failed_symbols_do_not_hide_a_usable_copy() {
    let dir = fixture(vec![dependency(LIB, "2.0.0.0")]);
    let root = dir.path().join("Consumer");
    let cache = root.join(".alpackages");
    fs::create_dir(&cache).unwrap();
    let failed = cache.join("failed.app");
    package(&failed, LIB, "3.0.0.0");
    let ws = Workspace::new();
    ws.package_load_failures
        .write()
        .unwrap()
        .push(al_symbols::PackageLoadFailure {
            path: failed,
            message: "private failure detail".into(),
        });
    let check =
        || serde_json::to_value(dependencies::issues(&ws, &find_project(&root).unwrap())).unwrap();
    let issues = check();
    assert_eq!(issues[0]["status"], "unresolved");
    assert!(!issues.to_string().contains("private failure detail"));
    package(&cache.join("good.app"), LIB, "2.0");
    assert_eq!(check(), json!([]));
}
