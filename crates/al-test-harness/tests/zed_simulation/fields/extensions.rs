//! Public requests against an extension file the caller has never opened,
//! and against successive unsaved versions of that same file.
use super::{at, manifest, FILE};
use al_test_harness::{
    apply_edits, completion_labels, definition_start, definition_uri, hover_content, LspClient,
};
use serde_json::json;
use std::fs;

const EXT: &str = "Ledger.TableExt.al";
const TABLES: &str = r#"namespace Dispatch.Core;
table 50111 "Print. ""Desk"""
{
    fields { field(1; "Entry No."; Integer) { } }
    keys { key(PK; "Entry No.") { Clustered = true; } }
}
table 50112 "Rétour. Job"
{
    fields { field(1; "Entry No."; Integer) { } }
    keys { key(PK; "Entry No.") { Clustered = true; } }
}
"#;
const FIRST: &str = r#"namespace Dispatch.Tasks; using Dispatch.Core;
tableextension 50116 "Print More" extends Dispatch.Core."Print. ""Desk""" { fields { field(50116; "Last Status"; Boolean) { } } procedure SetEntry(Value: Boolean) begin end; }"#;
// Keep the two declarations on the same physical line, with an astral
// character between them. A line number or byte offset is insufficient.
const SECOND: &str = r#" /* 📦 */ tableextension 50117 "Return More" extends "Rétour. Job" { fields { field(50117; "Last Status"; Date) { } } procedure SetEntry(Value: Date) begin end; }"#;
const EDIT: &str = r#"namespace Dispatch.Tasks;
using Dispatch.Core;
codeunit 50118 "Bind Extensions"
{
    procedure Confirm(Ready: Boolean; EntryDate: Date)
    var
        Ledger: Record "Print. ""Desk""";
        Returns: Record Dispatch.Core."Rétour. Job";
    begin
        Ledger.SetEntry(Ready);
        Returns.SetEntry(EntryDate);
        Ledger.Validate("Last Status", Ready);
        Returns.Validate("Last Status", EntryDate);
        Ready := Ledger."Last Status";
        EntryDate := Returns."Last Status";
    end;
}
"#;

async fn start(extensions: &str, source: &str) -> (tempfile::TempDir, LspClient) {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("app.json"), manifest().to_string()).unwrap();
    for (path, text) in [("Ledgers.al", TABLES), (EXT, extensions), (FILE, source)] {
        fs::write(project.path().join(path), text).unwrap();
    }
    let mut client = LspClient::spawn_zed(project.path(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, source).await;
    (project, client)
}

#[tokio::test]
async fn rename_and_navigation_distinguish_extension_owners_on_one_line() {
    let extensions = format!("{FIRST}{SECOND}");
    let (_project, mut client) = start(&extensions, EDIT).await;
    for (receiver, ty, id) in [("Ledger", "Boolean", 50116), ("Returns", "Date", 50117)] {
        for (name, declaration, uses) in [
            ("Last Status", format!(r#"field({id}; |"Last Status""#), 2),
            ("SetEntry", format!("procedure |SetEntry(Value: {ty})"), 1),
        ] {
            let spelling = if uses == 2 { r#""Last Status""# } else { name };
            let (row, col) = at(EDIT, &format!("{receiver}.|{spelling}"));
            let (line, character) = at(&extensions, &declaration);
            let def = client.definition(FILE, row, col + 2).await.unwrap();
            assert_eq!(definition_uri(&def), Some(client.file_uri(EXT).as_str()));
            assert_eq!(
                definition_start(&def),
                Some(&json!({ "line":line, "character":character }))
            );
            let hover = client.hover(FILE, row, col + 2).await.unwrap();
            assert!(hover_content(&hover).unwrap().contains(ty), "{hover}");

            let references = client.references(FILE, row, col + 2).await;
            assert_eq!(references.len(), uses + 1, "{references:?}");
            let edit = client
                .rename(FILE, row, col + 2, "EntryValue")
                .await
                .unwrap();
            let changes = edit["documentChanges"].as_array().unwrap();
            assert_eq!(changes.len(), 2, "{edit}");
            for (file, text) in [(FILE, EDIT), (EXT, extensions.as_str())] {
                let uri = client.file_uri(file);
                let change = changes
                    .iter()
                    .find(|c| c["textDocument"]["uri"] == uri)
                    .unwrap();
                let edits = change["edits"].as_array().unwrap();
                for edit in edits {
                    assert!(references
                        .iter()
                        .any(|r| r["uri"] == uri && r["range"] == edit["range"]));
                }
                let expected = if file == EXT {
                    if id == 50116 {
                        format!("{}{SECOND}", FIRST.replace(name, "EntryValue"))
                    } else {
                        format!("{FIRST}{}", SECOND.replace(name, "EntryValue"))
                    }
                } else {
                    let prefix = format!("{receiver}.");
                    EDIT.split_inclusive('\n')
                        .map(|line| {
                            if line.contains(&prefix) {
                                line.replace(name, "EntryValue")
                            } else {
                                line.to_owned()
                            }
                        })
                        .collect()
                };
                assert_eq!(apply_edits(text, edits), expected, "{receiver}.{name}");
            }
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn first_menu_after_a_discard_uses_the_saved_extension_target() {
    let source = EDIT
        .replace(
            "        Returns.SetEntry(EntryDate);",
            "        Returns.Reset();",
        )
        .replace(
            "        Returns.Validate(\"Last Status\", EntryDate);\n",
            "",
        )
        .replace("        EntryDate := Returns.\"Last Status\";\n", "");
    let (_project, mut client) = start(FIRST, &source).await;
    client.open_file_no_wait(EXT, FIRST).await;
    for phase in ["saved", "moved", "discarded"] {
        match phase {
            "moved" => {
                let (row, col) = at(FIRST, r#"extends |Dispatch.Core."Print. ""Desk""""#);
                let end = at(FIRST, r#"Dispatch.Core."Print. ""Desk"""| {"#);
                client
                    .change_range_no_wait(EXT, (row, col)..end, r#""Rétour. Job""#)
                    .await;
            }
            "discarded" => client.close_file(EXT).await,
            _ => {}
        }
        for receiver in ["Ledger", "Returns"] {
            let (row, col) = at(&source, &format!("{receiver}.|"));
            let items = client.completion(FILE, row, col).await;
            let labels = completion_labels(&items);
            let owns = (receiver == "Ledger") == (phase != "moved");
            for name in ["Last Status", "SetEntry"] {
                assert_eq!(
                    labels.contains(&name),
                    owns,
                    "{phase} {receiver}.{name} {labels:?}"
                );
            }
        }
        let (row, col) = at(&source, "Ledger.SetEntry(|");
        let help = client.signature_help(FILE, row, col).await;
        let label = help
            .as_ref()
            .and_then(|value| value["signatures"][0]["label"].as_str());
        assert_eq!(
            label.is_some_and(|s| s.contains("Value: Boolean")),
            phase != "moved",
            "{phase} {help:?}"
        );
    }
    client.shutdown().await;
}
