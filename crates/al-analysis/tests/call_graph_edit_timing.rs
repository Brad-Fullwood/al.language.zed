//! Timing of the call graph build and the transaction pass after a one
//! character body edit, on a synthetic set of 2,000 workspace codeunits and a
//! dependency package with 2,000 source files. Run by hand:
//! `cargo test -p al-analysis --test call_graph_edit_timing -- --ignored --nocapture`
//!
//! Each dependency codeunit calls the next one and modifies a record, and each
//! workspace codeunit calls its dependency codeunit and the next workspace
//! codeunit, so both the workspace and the dependency summaries have edges.

use std::io::{Cursor, Write};
use std::path::PathBuf;

const OBJECTS: usize = 2_000;

fn dependency_source(index: usize) -> String {
    let next = (index + 1) % OBJECTS;
    let mut procedures = String::new();
    for p in 0..5 {
        procedures.push_str(&format!(
            "    procedure P{p}()\n    var\n        Next: Codeunit \"Dep Codeunit {next}\";\n        Customer: Record Customer;\n    begin\n        Next.P{p}();\n        Customer.Modify();\n        Helper{p}();\n    end;\n\n    local procedure Helper{p}()\n    begin\n    end;\n\n"
        ));
    }
    format!(
        "codeunit {} \"Dep Codeunit {index}\"\n{{\n{procedures}}}\n",
        70_000 + index
    )
}

fn dependency_symbols() -> String {
    let codeunits: Vec<String> = (0..OBJECTS)
        .map(|index| {
            let methods: Vec<String> = (0..5)
                .map(|p| format!("{{ \"Name\": \"P{p}\" }}"))
                .collect();
            format!(
                "{{ \"Id\": {}, \"Name\": \"Dep Codeunit {index}\", \"Methods\": [{}] }}",
                70_000 + index,
                methods.join(", ")
            )
        })
        .collect();
    format!("{{ \"Codeunits\": [{}] }}", codeunits.join(",\n"))
}

fn write_dependency_package(directory: &std::path::Path) -> PathBuf {
    let app_path = directory.join("Synthetic_Dependency.app");
    let manifest = r#"<?xml version="1.0" encoding="utf-8"?>
<Package><App Id="00000000-0000-0000-0000-000000000123" Name="Synthetic Dependency" Publisher="Test" Version="1.0.0.0" /></Package>"#;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"NAVX");
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 28]);
    let mut archive_bytes = Vec::new();
    {
        let mut archive = zip::ZipWriter::new(Cursor::new(&mut archive_bytes));
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file("NavxManifest.xml", options).unwrap();
        archive.write_all(manifest.as_bytes()).unwrap();
        archive.start_file("SymbolReference.json", options).unwrap();
        archive.write_all(dependency_symbols().as_bytes()).unwrap();
        for index in 0..OBJECTS {
            archive
                .start_file(format!("src/DepCodeunit{index}.Codeunit.al"), options)
                .unwrap();
            archive
                .write_all(dependency_source(index).as_bytes())
                .unwrap();
        }
        archive.finish().unwrap();
    }
    bytes.extend_from_slice(&archive_bytes);
    std::fs::write(&app_path, bytes).unwrap();
    app_path
}

fn workspace_source(index: usize, extra: &str) -> String {
    let next = (index + 1) % OBJECTS;
    let mut procedures = String::new();
    for p in 0..5 {
        procedures.push_str(&format!(
            "    procedure Run{p}()\n    var\n        Dep: Codeunit \"Dep Codeunit {index}\";\n        Next: Codeunit \"Ws Codeunit {next}\";\n    begin\n        Dep.P{p}();\n        Next.Run{p}();{extra}\n    end;\n\n"
        ));
    }
    format!(
        "codeunit {} \"Ws Codeunit {index}\"\n{{\n{procedures}}}\n",
        50_000 + index
    )
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[values.len() / 2]
}

/// The synthetic workspace with its dependency package loaded, and the URI
/// of the open file the tests edit.
fn synthetic_workspace() -> (tempfile::TempDir, al_workspace::Workspace, url::Url) {
    let directory = tempfile::tempdir().unwrap();
    let app_path = write_dependency_package(directory.path());
    let ws = al_workspace::Workspace::new();
    ws.symbols
        .load_packages(std::slice::from_ref(&app_path))
        .expect("valid synthetic package");
    ws.invalidate_insight_graph();

    let root = directory.path().join("project");
    let mut edited = None;
    for index in 0..OBJECTS {
        let path = root.join(format!("WsCodeunit{index}.Codeunit.al"));
        let uri = url::Url::from_file_path(&path).unwrap();
        let text = workspace_source(index, "");
        if index == 0 {
            ws.documents.open(uri.clone(), text.clone()).unwrap();
            al_workspace::on_document_change(&ws, &uri, &text);
            edited = Some(uri);
        } else {
            ws.file_index.add_file(path, text);
        }
    }
    ws.invalidate_insight_graph();
    (directory, ws, edited.unwrap())
}

#[test]
#[ignore = "timing, run by hand"]
fn call_graph_build_after_a_body_edit() {
    let (_directory, ws, uri) = synthetic_workspace();
    let cold = std::time::Instant::now();
    drop(ws.get_or_build_call_graph().unwrap());
    println!(
        "cold build with the dependency source index: {:.0} ms",
        cold.elapsed().as_secs_f64() * 1_000.0
    );
    al_analysis::queries::transaction_lint::transaction_lints(&ws).unwrap();

    let mut builds = Vec::new();
    let mut passes = Vec::new();
    for round in 0..7 {
        // One character more or less in a procedure body.
        let text = workspace_source(0, if round % 2 == 0 { " " } else { "" });
        ws.documents
            .replace_or_open(uri.clone(), text.clone())
            .unwrap();
        al_workspace::on_document_change(&ws, &uri, &text);
        let start = std::time::Instant::now();
        drop(ws.get_or_build_call_graph().unwrap());
        let build = start.elapsed().as_secs_f64() * 1_000.0;
        let start = std::time::Instant::now();
        al_analysis::queries::transaction_lint::transaction_lints(&ws).unwrap();
        let pass = start.elapsed().as_secs_f64() * 1_000.0;
        if round >= 2 {
            builds.push(build);
            passes.push(pass);
        }
    }
    println!(
        "after a one character body edit, median of 5: call graph build {:.1} ms (all {:?}), transaction pass on the built graph {:.1} ms (all {:?})",
        median(builds.clone()),
        builds.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
        median(passes.clone()),
        passes.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
    );
    println!("call graph builds counted: {}", ws.call_graph_build_count());
    let (reused, replayed) = ws.call_graph_reuse_counts();
    println!(
        "builds that reused the kept build: {reused}, summary passes replayed: {replayed}, recorded summary edges held: {} bytes",
        ws.kept_summary_edges_bytes()
    );
}

/// The open file with a parameter added to its first procedure, a declaration
/// edit that keeps the procedure names.
fn with_parameter(source: &str) -> String {
    source.replacen("procedure Run0()", "procedure Run0(Value: Integer)", 1)
}

#[test]
#[ignore = "timing, run by hand"]
fn fast_diagnostics_after_a_call_graph_build() {
    let (_directory, ws, uri) = synthetic_workspace();
    let config = al_project::config::AlConfig::default();
    drop(ws.get_or_build_call_graph().unwrap());
    al_analysis::queries::diagnostics::syntax_diagnostics_fast_at_root(&ws, &uri, &config, None);

    for (label, declaration) in [("body edit", false), ("declaration edit", true)] {
        let mut times = Vec::new();
        let mut builds = 0;
        for round in 0..7 {
            let mut text = workspace_source(0, if round % 2 == 0 { " " } else { "" });
            if declaration && round % 2 == 0 {
                text = with_parameter(&text);
            }
            ws.documents
                .replace_or_open(uri.clone(), text.clone())
                .unwrap();
            al_workspace::on_document_change(&ws, &uri, &text);
            drop(ws.get_or_build_call_graph().unwrap());
            let start = std::time::Instant::now();
            let before = al_analysis::queries::diagnostics::package_binding_table_builds(&ws);
            al_analysis::queries::diagnostics::syntax_diagnostics_fast_at_root(
                &ws, &uri, &config, None,
            );
            if round >= 2 {
                builds +=
                    al_analysis::queries::diagnostics::package_binding_table_builds(&ws) - before;
                times.push(start.elapsed().as_secs_f64() * 1_000.0);
            }
        }
        println!(
            "fast diagnostics after a {label} and a call graph build, median of 5: {:.1} ms (all {:?}), package table builds in the 5: {builds}",
            median(times.clone()),
            times.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
        );
    }
}
