use super::*;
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
    package_with_symbols(path, id, version, b"{}");
}

fn package_with_symbols(path: &Path, id: &str, version: &str, symbols: &[u8]) {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("NavxManifest.xml", options).unwrap();
    write!(
        zip,
        r#"<Package><App Id="{id}" Name="Library" Publisher="Demo" Version="{version}"/></Package>"#
    )
    .unwrap();
    zip.start_file("SymbolReference.json", options).unwrap();
    zip.write_all(symbols).unwrap();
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
    let mut config = ws.config.try_write().unwrap();
    config.package_cache_path = Some("cache".into());
    config.app_local_folder_paths = vec!["extra".into()];
    drop(config);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(crate::initialize_core_workspace(&ws, &dir.join("Consumer")))
        .unwrap();
    serde_json::to_value(doctor(&ws)).unwrap()["project"].clone()
}

#[test]
fn doctor_checks_selected_manifests_in_declaration_order() {
    let dir = fixture(vec![
        dependency(OTHER, "1.0.0.0"),
        dependency(LIB, "2.10.0.0"),
    ]);
    let root = dir.path();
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
    let cache = dir.path().join("Consumer/cache");
    package_with_symbols(
        &cache.join("failed.app"),
        LIB,
        "3.0.0.0",
        b"private failure detail",
    );
    let issues = report(dir.path())["dependencyIssues"].clone();
    assert_eq!(issues[0]["status"], "unresolved");
    assert!(!issues.to_string().contains("private failure detail"));
    assert!(issues[0]["advice"].as_str().unwrap().contains("failed.app"));
    package(&cache.join("good.app"), LIB, "2.0");
    assert!(report(dir.path()).get("dependencyIssues").is_none());
}

#[test]
fn insufficient_winner_points_to_a_failed_candidate_that_could_meet_the_minimum() {
    for (good, failed) in [("a.app", "b.app"), ("b.app", "a.app")] {
        let dir = fixture(vec![dependency(LIB, "3.0.0.0")]);
        let cache = dir.path().join("Consumer/cache");
        package(&cache.join(good), LIB, "2.0.0.0");
        package_with_symbols(&cache.join(failed), LIB, "3.0", b"private failure detail");
        let project = report(dir.path());
        let issue = &project["dependencyIssues"][0];
        assert_eq!(issue["status"], "unresolved");
        assert!(issue["advice"].as_str().unwrap().contains(failed));
        assert!(!project.to_string().contains("private failure detail"));
    }
}

#[test]
fn insufficient_winner_distinguishes_old_and_unverifiable_failures() {
    for (version, expected) in [("2.9", "incompatible"), ("preview", "unresolved")] {
        let dir = fixture(vec![dependency(LIB, "3.0.0.0")]);
        let cache = dir.path().join("Consumer/cache");
        package(&cache.join("good.app"), LIB, "2.0");
        package_with_symbols(
            &cache.join("failed.app"),
            LIB,
            version,
            b"private failure detail",
        );
        let project = report(dir.path());
        let issue = &project["dependencyIssues"][0];
        assert_eq!(issue["status"], expected);
        assert_eq!(
            issue["advice"].as_str().unwrap().contains("failed.app"),
            expected == "unresolved"
        );
        assert!(!project.to_string().contains("private failure detail"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_uses_the_loaded_winner_even_when_versions_do_not_compare() {
    for (first, second) in [("preview", "28.0.0.0"), ("28.0.0.0", "preview")] {
        let dir = fixture(vec![dependency(LIB, "28.0.0.0")]);
        let root = dir.path().join("Consumer");
        let cache = root.join(".alpackages");
        fs::create_dir(&cache).unwrap();
        package(&cache.join("a.app"), LIB, first);
        package(&cache.join("b.app"), LIB, second);
        let ws = Workspace::new();
        crate::initialize_core_workspace(&ws, &root).await.unwrap();
        assert_eq!(ws.package_info.read().unwrap()[0].version, first);
        let project = serde_json::to_value(doctor(&ws)).unwrap()["project"].clone();
        if first == "preview" {
            let issue = &project["dependencyIssues"][0];
            assert_eq!(issue["status"], "unresolved");
            assert!(issue["advice"].as_str().unwrap().contains("a.app"));
            assert_eq!(issue["availableVersions"], json!([first, second]));
        } else {
            assert!(project.get("dependencyIssues").is_none());
        }
    }
}

#[test]
fn doctor_does_not_normalize_ids_beyond_the_loader() {
    let dir = fixture(vec![
        dependency(&format!("{{{LIB}}}"), "1.0.0.0"),
        dependency(&LIB.replace('-', ""), "1.0.0.0"),
        dependency(&LIB.to_uppercase(), "1.0.0.0"),
    ]);
    package(
        &dir.path().join("Consumer/cache/library.app"),
        LIB,
        "1.0.0.0",
    );
    let project = report(dir.path());
    let issues = project["dependencyIssues"].as_array().unwrap();
    assert_eq!(issues.len(), 2);
    assert!(issues.iter().all(|issue| issue["status"] == "missing"));
}
