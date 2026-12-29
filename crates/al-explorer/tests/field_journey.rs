use serde_json::Value;
use std::process::{Command, Output};

const DEMO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/Dispatch.al");

fn run(args: &[&str]) -> Output {
    let scratch = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(scratch.path())
        .args(["field-journey", DEMO])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn bound_dispatch_sites_only() {
    let output = run(&["8", "18", "--compact"]);
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let sites = json["sites"].as_array().unwrap();
    assert_eq!(
        sites
            .iter()
            .map(|s| (
                s["line"].as_u64().unwrap(),
                s["column"].as_u64().unwrap(),
                s["kind"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            (8, 18, "declaration"),
            (17, 18, "assignment"),
            (29, 27, "validate"),
            (60, 34, "read"),
            (87, 40, "read"),
            (102, 27, "unknown")
        ],
        "{json}"
    );
    assert_eq!(json["dynamic_lookups"].as_array().unwrap().len(), 1);
    assert_eq!(json["dynamic_lookups"][0]["line"], 39);
    assert_eq!(sites[2]["subscriber"], true);
    assert_eq!(sites[2]["procedure"], "ApplyOverride");
    assert_eq!(sites[3]["object"], "page Demo Dispatch Card");
    assert_eq!(sites[4]["object"], "report Demo Dispatch List");
    assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 1);
    let text = run(&["8", "21"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("ApplyOverride [subscriber]") && text.contains("Dispatch.al:29:27"),
        "{text}"
    );
}

#[test]
fn refuse_unresolved_or_ambiguous_selections() {
    let scratch = tempfile::tempdir().unwrap();
    let other = scratch.path().join("Duplicate.al");
    std::fs::write(
        &other,
        r#"table 50200 "Demo Dispatch" { fields { field(1; X; Integer) { } } }"#,
    )
    .unwrap();
    for args in [
        &["17", "18", "--json"][..],
        &["0", "18", "--json"],
        &["8", "18", other.to_str().unwrap(), "--json"],
        &["8", "18", "--ask-tenant", "--json"],
    ] {
        let output = run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"].is_string());
    }
}

#[test]
fn explicit_source_set_with_utf16_and_an_unresolved_receiver() {
    let scratch = tempfile::tempdir().unwrap();
    let extra = scratch.path().join("Extra.al");
    let source = r#"codeunit 50201 Extra
{
    procedure CopyValue(D: Record "Demo Dispatch"; Other: Record Missing)
    var
        Route: Code[10];
    begin
        /* 🚚 */ Route := D."Route Code";
        Other."Route Code" := 'NO';
    end;
}"#;
    std::fs::write(&extra, source).unwrap();
    let path = extra.to_str().unwrap();
    let output = run(&["8", "18", path, path, "--json"]);
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let sites = json["sites"].as_array().unwrap();
    let extra_sites = sites
        .iter()
        .filter(|s| s["file"] == path)
        .collect::<Vec<_>>();
    assert_eq!(extra_sites.len(), 1, "{json}");
    assert_eq!(extra_sites[0]["kind"], "read");
    assert_eq!(extra_sites[0]["line"], 7);
    assert_eq!(
        extra_sites[0]["column"],
        "        /* 🚚 */ Route := D.".encode_utf16().count() + 1
    );
}

#[test]
fn validate_value_is_a_read_even_when_the_destination_has_the_same_name() {
    let scratch = tempfile::tempdir().unwrap();
    let extra = scratch.path().join("Copy.al");
    std::fs::write(
        &extra,
        r#"codeunit 50211 Extra {
    procedure CopyValue(D: Record "Demo Dispatch"; O: Record "Other Dispatch")
    begin
        O.Validate("Route Code", D."Route Code");
        D.Validate("Route Code", D."Route Code");
        D.SetRange("Route Code", 'ROAD');
    end;
}"#,
    )
    .unwrap();
    let path = extra.to_str().unwrap();
    let output = run(&["8", "18", path, "--json"]);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let uses = json["sites"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["file"] == path)
        .map(|s| s["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(uses, ["read", "validate", "read", "unknown"]);
}
