//! Live test of the disk change flag of the semantic bridge. It sets the
//! process wide "watched" state, so it runs in its own test binary.
//!
//! Point `AL_TOOL_PATH` at the folder holding
//! `Microsoft.Dynamics.Nav.CodeAnalysis.dll` and `AL_PACKAGE_CACHE_PATH` at a
//! Microsoft symbol set, then run with `--ignored`.

#![cfg(feature = "semantic")]

use std::path::PathBuf;

use al_semantic::{AnalyzeProjectRequest, SemanticBridge};

const APP_JSON: &str = r#"{
  "id": "6e3a3a52-0d8f-4f3a-9a53-5b1d1f7f0c02",
  "name": "Disk Probe",
  "publisher": "Probe",
  "version": "1.0.0.0",
  "platform": "1.0.0.0",
  "application": "26.0.0.0",
  "idRanges": [{ "from": 50000, "to": 50099 }],
  "runtime": "13.0"
}"#;

fn listings(stats: &serde_json::Value) -> u64 {
    stats["projectListings"]
        .as_u64()
        .expect("stats carries projectListings")
}

/// With watched events, a request with no event since the last one keeps the
/// runtime's file list, and an event makes the next request list the folder
/// and see a file added on disk.
#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and the Microsoft AL toolchain; run with --ignored"]
async fn live_bridge_lists_the_project_only_after_a_disk_change() {
    let dir = PathBuf::from(std::env::var_os("AL_TOOL_PATH").expect("AL_TOOL_PATH"));
    let dll = dir.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
    let package_cache =
        PathBuf::from(std::env::var_os("AL_PACKAGE_CACHE_PATH").expect("AL_PACKAGE_CACHE_PATH"));
    let bridge = SemanticBridge::new(&dll, "live-disk").expect("the bridge initializes");
    al_semantic::bridge::watch_disk_changes();

    let project = tempfile::tempdir().expect("temp project");
    let root = project.path().to_path_buf();
    std::fs::write(root.join("app.json"), APP_JSON).unwrap();
    std::fs::write(root.join("A.al"), "codeunit 50000 A { }\n").unwrap();
    let request = || AnalyzeProjectRequest {
        project_root: root.clone(),
        package_cache: package_cache.clone(),
        analyzers: Vec::new(),
        open_documents: Vec::new(),
    };

    let start = listings(&bridge.stats().await.unwrap());
    bridge.analyze_project(request()).await.unwrap();
    let first = listings(&bridge.stats().await.unwrap());
    assert_eq!(first, start + 1, "the first request lists the folder");

    let broken = root.join("Broken.al");
    std::fs::write(
        &broken,
        "codeunit 50001 Broken { trigger OnRun() begin Missing(); end; }\n",
    )
    .unwrap();
    let unchanged = bridge.analyze_project(request()).await.unwrap();
    assert_eq!(
        listings(&bridge.stats().await.unwrap()),
        first,
        "a request with no event listed the folder"
    );
    assert!(unchanged.iter().all(|d| d.file != broken));

    al_semantic::bridge::note_disk_change();
    let changed = bridge.analyze_project(request()).await.unwrap();
    assert_eq!(listings(&bridge.stats().await.unwrap()), first + 1);
    assert!(
        changed
            .iter()
            .any(|d| d.file == broken && d.severity == "error"),
        "the file added on disk is seen after the event: {changed:#?}"
    );
}
