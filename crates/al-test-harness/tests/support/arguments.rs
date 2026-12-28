//! Type into a call, accept a quoted local and reopen the saved result.
//! Both the fast editor test and the compiler gate exercise this sequence.

use super::refactors::find_position;
use al_test_harness::{
    apply_edits, completion_labels, definition_start, definition_uri, hover_content, sig_label,
    LspClient,
};
use serde_json::{json, Value};

const QUEUE: &str = "Queue.Codeunit.al";
const SUBTYPE: &str = r#"Dispatch.Live."Print. ""Slip""""#;
const DEVICE: &str = r#"namespace Dispatch.Live;

codeunit 50110 "Print. ""Slip"""
{
    procedure Issue()
    begin
    end;
}
"#;
const ORIGINAL: &str = r#"namespace Dispatch.Tasks;

codeunit 50111 "Print Queue"
{
    procedure Submit()
    var
        "First Device", "Spare Device": Codeunit Dispatch.Live."Print. ""Slip""";
        SpareCount: Integer;
    begin
        /* 📦 */ Print("First Device");
    end;

    local procedure Print(var Device: Codeunit Dispatch.Live."Print. ""Slip""")
    begin
        Device.Issue();
    end;
}
"#;

pub fn printer_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    for (file, text) in [
        (
            "app.json",
            include_str!("../../editor-e2e/arguments/app.json"),
        ),
        ("Device.Codeunit.al", DEVICE),
        (QUEUE, ORIGINAL),
    ] {
        std::fs::write(project.path().join(file), text).unwrap();
    }
    project
}

/// Zed uses the server edit when present. With no suffix, a plain label
/// or insertText replaces the prefix immediately before the caret.
pub fn completion_edit(item: &Value, range: Value) -> Value {
    let edit = item.get("textEdit").cloned().unwrap_or_else(|| {
        json!({
            "range":range,"newText":item.get("insertText").unwrap_or(&item["label"])
        })
    });
    assert_eq!(edit["range"], range);
    edit
}

pub async fn select_spare_printer(root: &std::path::Path) {
    let mut client = LspClient::spawn_zed(root, json!({"al":{"enableCodeAnalysis":false}}))
        .await
        .unwrap();
    let file = root.join(QUEUE);
    assert_eq!(client.open_file_no_wait(QUEUE, ORIGINAL).await, 0);
    let (line, start) = find_position(ORIGINAL, r#""First Device");"#).unwrap();
    let end = start + r#""First Device""#.encode_utf16().count() as u32;
    let cursor = |col| json!({"line":line,"character":col});
    let mut caret = start;
    client
        .change_range_no_wait(QUEUE, (line, start)..(line, end), "")
        .await;
    let mut menu = Vec::new();
    for prefix in ["", "S", "p", "a"] {
        if !prefix.is_empty() {
            let pos = (line, caret);
            client.change_range_no_wait(QUEUE, pos..pos, prefix).await;
            caret += 1;
        }
        menu = client.completion(QUEUE, line, caret).await;
        let mut names = completion_labels(&menu);
        names.sort_unstable();
        if prefix.is_empty() {
            assert_eq!(names, ["First Device", "Spare Device"], "{menu:?}");
        } else {
            assert!(
                names.contains(&"Spare Device") && !names.contains(&"SpareCount"),
                "{menu:?}"
            );
        }
    }
    let signature = client.signature_help(QUEUE, line, caret).await.unwrap();
    assert_eq!(
        sig_label(&signature),
        Some(format!("Print(var Device: Codeunit {SUBTYPE})").as_str())
    );
    let item = menu.iter().find(|v| v["label"] == "Spare Device").unwrap();
    assert_eq!(item["detail"], format!("Codeunit {SUBTYPE}"));
    let edit = completion_edit(item, json!({"start":cursor(start),"end":cursor(caret)}));
    let typed = ORIGINAL.replace(r#"Print("First Device");"#, "Print(Spa);");
    let accepted = apply_edits(&typed, std::slice::from_ref(&edit));
    assert_eq!(
        accepted,
        ORIGINAL.replace(r#"Print("First Device");"#, r#"Print("Spare Device");"#)
    );
    client
        .change_range_no_wait(
            QUEUE,
            (line, start)..(line, caret),
            edit["newText"].as_str().unwrap(),
        )
        .await;
    std::fs::write(&file, &accepted).unwrap();
    client.notify_saved(QUEUE).await;
    client.close_file(QUEUE).await;
    let saved = std::fs::read_to_string(file).unwrap();
    assert_eq!(client.open_file_no_wait(QUEUE, &saved).await, 0);
    let card = client.hover(QUEUE, line, start + 2).await.unwrap();
    assert!(
        hover_content(&card)
            .unwrap()
            .contains(&format!(r#""Spare Device": Codeunit {SUBTYPE}"#)),
        "{card}"
    );
    let def = client.definition(QUEUE, line, start + 2).await.unwrap();
    let (row, col) = find_position(&saved, r#""Spare Device":"#).unwrap();
    assert_eq!(definition_uri(&def), Some(client.file_uri(QUEUE).as_str()));
    assert_eq!(
        definition_start(&def),
        Some(&json!({"line":row, "character":col}))
    );
    client.shutdown().await;
}
