//! Synthetic offline Copy details samples. No daemon or tenant required.
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const CALL: &str =
    r#""Dispatch Rules"(CodeUnit 50101).ShipNow line 8 - Demo by Example version 1.2.3.4"#;
const ACTION: &str = r#""Dispatch Card"(Page 50102)."Send - OnAction"(Trigger) line 3"#;

fn app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("app.json"),
        r#"{
        // Local source can be ahead of the trace
        "id":"56db6316-61b1-4691-963d-e371cf66a012",
        "name":"Demo", "publisher":"Example", "version":"1.2.3.5"
    }"#,
    )
    .unwrap();
    fs::create_dir(root.join("Source Files")).unwrap();
    fs::write(
        root.join("Source Files/Dispatch Rules.AL"),
        r#"codeunit 50101 "Dispatch Rules"
{
    [TryFunction]
    procedure ShipNow()
    begin
    end;

    procedure Send(Value: Integer)
    begin
    end;

    procedure Send(Value: Text)
    begin
    end;
}
page 50102 "Dispatch Card"
{
    actions
    {
        area(Processing)
        {
            action(Preview)
            {
                trigger OnAction()
                begin
                end;
            }
            action(Send)
            {
                trigger OnAction()
                begin
                end;
            }
        }
    }
}
"#,
    )
    .unwrap();
    dir
}

fn run(root: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(root)
        .arg("stack")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("PRIVATE"));
    }
    out
}

#[test]
fn stdin_keeps_order_and_offsets_without_echoing_copy_details() {
    let dir = app();
    let input = format!(
        "Error message: PRIVATE\r\nC:\\PRIVATE\\source.al\r\nAL call stack:\\{CALL}\\{ACTION}\nSession ID: PRIVATE\n{CALL}"
    );
    let out = run(dir.path(), &["--json"], &input);
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["status"], "declaration");
    assert_eq!(rows[0]["line"], 4);
    assert_eq!(rows[0]["offset"], 8);
    assert_eq!(rows[1]["line"], 30);
    assert_eq!(rows[1]["offset"], 3);
    assert_eq!(rows[0], rows[2]);
    assert!(
        Path::new(rows[1]["file"].as_str().unwrap()).ends_with("Source Files/Dispatch Rules.AL")
    );
}

#[test]
fn file_and_explicit_project_with_spaces_use_declaration_lines() {
    let dir = app();
    let root = dir.path();
    fs::write(
        root.join("PRIVATE stack.txt"),
        format!("PRIVATE\n{CALL}\n{ACTION}"),
    )
    .unwrap();
    let out = run(root, &["PRIVATE stack.txt", "--project", "."], "PRIVATE");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Dispatch Rules.AL:4 (declaration)"), "{text}");
    assert!(text.contains("BC offset 8"));
    assert!(text.contains("Dispatch Rules.AL:30 (declaration)"));
}

#[test]
fn overloads_unknown_objects_wrong_actions_and_other_apps_do_not_get_locations() {
    let dir = app();
    let input = [
        CALL.replace("ShipNow", "Send"),
        CALL.replace("50101", "50103"),
        ACTION.replace("Send - ", ""),
        ACTION.replace("Send", "Absent"),
        CALL.replace("Example", "PRIVATE"),
        CALL.replace("Dispatch Rules", "Dispatch Rules 2"),
        CALL.replace("CodeUnit", "Table"),
    ]
    .join("\\n");
    let out = run(dir.path(), &["--compact"], &input);
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        rows.iter()
            .map(|v| v["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "ambiguous",
            "missing",
            "ambiguous",
            "missing",
            "other_app",
            "missing",
            "missing"
        ]
    );
    assert!(
        rows.iter()
            .all(|v| v.get("line").is_none() && v.get("file").is_none())
    );
}

#[test]
fn refuses_bad_or_excessive_input_without_disclosing_text_or_paths() {
    let dir = app();
    fs::write(dir.path().join("PRIVATE.txt"), "x".repeat(100_001)).unwrap();
    for out in [
        run(dir.path(), &["--json"], "PRIVATE: no trace"),
        run(
            dir.path(),
            &["--json"],
            &format!("{CALL}\n{}", "x".repeat(100_001)),
        ),
        run(dir.path(), &["--json"], &format!("{CALL}\n").repeat(101)),
        run(dir.path(), &["PRIVATE.txt", "--json"], ""),
        run(dir.path(), &["PRIVATE-missing.txt", "--json"], ""),
        run(dir.path(), &["--ask-tenant", "--json"], ""),
    ] {
        assert!(!out.status.success(), "{out:?}");
        assert!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"].is_string());
    }
}

#[test]
fn nested_apps_are_excluded_but_duplicate_local_declarations_are_ambiguous() {
    let dir = app();
    let root = dir.path();
    let nested = root.join("Other");
    fs::create_dir(&nested).unwrap();
    fs::copy(root.join("app.json"), nested.join("app.json")).unwrap();
    let duplicate = r#"codeunit 50101 "Dispatch Rules" { procedure ShipNow() begin end; }"#;
    fs::write(nested.join("Duplicate.al"), duplicate).unwrap();
    let input = CALL.replace("ShipNow", "shipnow()");
    let status = || {
        let out = run(root, &["--json"], &input);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0]["status"].clone()
    };
    assert_eq!(status(), "declaration");
    fs::write(root.join("Duplicate.al"), duplicate).unwrap();
    assert_eq!(status(), "ambiguous");
}

#[test]
fn quoted_names_keep_frame_delimiters_and_caller_order() {
    let dir = app();
    fs::write(
        dir.path().join("Quoted.al"),
        r#"codeunit 50103 "Dispatch (EU). V2"
{
    procedure "Check line 2 ""now"""()
    begin
    end;
}"#,
    )
    .unwrap();
    let input = format!(
        r#""dispatch (eu). v2"(Codeunit 50103)."CHECK line 2 ""NOW""" line 7
"Dispatch Rules"(CodeUnit 50101).Missing line 1
{CALL}"#
    );
    let out = run(dir.path(), &["--json"], &input);
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["line"], 3);
    assert_eq!(rows[0]["offset"], 7);
    assert_eq!(rows[1]["status"], "missing");
    assert_eq!(rows[2]["line"], 4);
}
