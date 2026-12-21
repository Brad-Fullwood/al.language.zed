//! Live test of the memory a run of project analyses keeps. It reads the
//! managed heap of the process wide .NET runtime, so it runs in its own test
//! binary.
//!
//! Point `AL_TOOL_PATH` at the folder holding
//! `Microsoft.Dynamics.Nav.CodeAnalysis.dll` and `AL_PACKAGE_CACHE_PATH` at a
//! Microsoft symbol set, then run with `--ignored`.

#![cfg(feature = "semantic")]

use std::path::PathBuf;

use al_semantic::{AnalyzeProjectRequest, SemanticBridge};

const APP_JSON: &str = r#"{
  "id": "0b1f5f7e-6a43-4b8e-9d55-7c6f1e2a9b31",
  "name": "Memory Probe",
  "publisher": "Probe",
  "version": "1.0.0.0",
  "platform": "1.0.0.0",
  "application": "26.0.0.0",
  "idRanges": [{ "from": 50000, "to": 50199 }],
  "runtime": "13.0"
}"#;

const FILES: u32 = 60;

/// A codeunit with enough statements that binding it costs memory.
fn codeunit(id: u32) -> String {
    let mut procedures = String::new();
    for p in 0..10 {
        procedures.push_str(&format!(
            "    procedure Step{p}(Value: Integer): Integer\n    var\n        Total: Integer;\n        Index: Integer;\n        Name: Text[50];\n    begin\n        for Index := 1 to Value do begin\n            Total += Index * {p};\n            Name := Format(Total);\n            if StrLen(Name) > 10 then\n                exit(Total);\n        end;\n        exit(Total + Step{q}(Value - 1));\n    end;\n\n",
            q = (p + 1) % 10
        ));
    }
    format!("codeunit {id} \"Probe {id}\"\n{{\n{procedures}}}\n")
}

fn stat(stats: &serde_json::Value, key: &str) -> u64 {
    stats[key]
        .as_u64()
        .unwrap_or_else(|| panic!("stats carries {key}: {stats}"))
}

/// Each analysis with analyzers used to make a new instance of every analyzer.
/// The static AnalyzerManager of CodeAnalysis keeps state per instance, with
/// the compilation it analyzed, so every past analysis stayed alive. Seven
/// analyses in a row now keep no more than one analysis keeps.
#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and the Microsoft AL toolchain; run with --ignored"]
async fn live_bridge_analyses_in_a_row_keep_one_analysis_alive() {
    let dir = PathBuf::from(std::env::var_os("AL_TOOL_PATH").expect("AL_TOOL_PATH"));
    let dll = dir.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
    let package_cache =
        PathBuf::from(std::env::var_os("AL_PACKAGE_CACHE_PATH").expect("AL_PACKAGE_CACHE_PATH"));
    let bridge = SemanticBridge::new(&dll, "live-memory").expect("the bridge initializes");

    let project = tempfile::tempdir().expect("temp project");
    let root = project.path().to_path_buf();
    std::fs::write(root.join("app.json"), APP_JSON).unwrap();
    for n in 0..FILES {
        std::fs::write(
            root.join(format!("Probe{n}.Codeunit.al")),
            codeunit(50000 + n),
        )
        .unwrap();
    }
    let request = || AnalyzeProjectRequest {
        project_root: root.clone(),
        package_cache: package_cache.clone(),
        analyzers: vec!["CodeCop".to_string(), "UICop".to_string()],
        open_documents: Vec::new(),
    };

    // The first analysis loads the symbols and builds the project
    // compilation. The second is the first one that only analyzes.
    let findings = |entries: Vec<al_semantic::bridge::DiagnosticEntry>| {
        let mut lines: Vec<String> = entries.iter().map(|e| format!("{e:?}")).collect();
        lines.sort();
        lines
    };
    let first_findings = findings(bridge.analyze_project(request()).await.unwrap());
    let first = bridge.stats().await.unwrap();
    bridge.analyze_project(request()).await.unwrap();
    let second = bridge.stats().await.unwrap();
    let mut last_findings = Vec::new();
    for _ in 0..5 {
        last_findings = findings(bridge.analyze_project(request()).await.unwrap());
    }
    let last = bridge.stats().await.unwrap();
    // The reused analyzer instances must report what new ones reported.
    assert!(
        !first_findings.is_empty(),
        "CodeCop and UICop report findings on the probe"
    );
    assert_eq!(
        last_findings, first_findings,
        "analysis 7 reports other findings than analysis 1"
    );

    let heap = |s: &serde_json::Value| stat(s, "managedHeapBytes") as i64;
    eprintln!(
        "managed heap after analyses 1, 2 and 7: {} {} {} bytes, analyzer instances {} {} {}",
        heap(&first),
        heap(&second),
        heap(&last),
        stat(&first, "analyzerInstancesCreated"),
        stat(&second, "analyzerInstancesCreated"),
        stat(&last, "analyzerInstancesCreated"),
    );
    assert_eq!(
        stat(&last, "analyzerInstancesCreated"),
        stat(&first, "analyzerInstancesCreated"),
        "later analyses made new analyzer instances"
    );
    // One analysis keeps what analysis 2 added over analysis 1, with a floor
    // of 4 MB for heap noise. Five more analyses must not add more than that.
    let one = (heap(&second) - heap(&first)).max(4 << 20);
    assert!(
        heap(&last) - heap(&second) <= one,
        "five more analyses kept {} bytes, one keeps {one}",
        heap(&last) - heap(&second)
    );
}
