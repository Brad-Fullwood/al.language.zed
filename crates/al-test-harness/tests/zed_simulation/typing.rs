//! Replay the order observed in isolated Zed. Typing does not wait for the
//! previous menu, highlight or go-to-definition response.

use super::find_position;
use al_test_harness::{
    apply_edits, completion_labels, definition_start_line, definition_uri, sig_label, LspClient,
};
use serde_json::{json, Value};

const FILE: &str = "Delivery.Codeunit.al";
const ORIGINAL: &str = include_str!("../../editor-e2e/arguments/src/Delivery.Codeunit.al");

fn menu(reply: &Value) -> &[Value] {
    reply
        .get("items")
        .unwrap_or(reply)
        .as_array()
        .expect("completion list")
}

fn check_choices(reply: &Value, call: &str, want: &str) {
    let labels = completion_labels(menu(reply));
    for name in [
        "DeliveryAllowed",
        "DeliveryDate",
        "DeliveryColumn",
        "DeliverySeparator",
    ] {
        assert_eq!(
            labels.contains(&name),
            name == want || (want == "true" && name == "DeliveryAllowed"),
            "{call} offered {name} while typing {want}"
        );
    }
    let wrong_type: &[&str] = match call {
        "SetFlag(" => &["DeliveryDate", "Today", "false", "true"],
        _ if want == "DeliveryDate" => &["InvoiceReady", "DeliveryAllowed", "false", "true"],
        "Parts := CaptionText.Split('::', '📦', " | "Ref.AddLoadFields(1, 2, 3, " => {
            &["InvoiceReady", "false", "true"]
        }
        _ => &["DeliveryDate", "Today", "WorkDate"],
    };
    assert!(
        labels.contains(&want) && !wrong_type.iter().any(|item| labels.contains(item)),
        "{call} should offer {want}: {labels:?}"
    );
}

#[tokio::test]
async fn type_through_overloads_while_previous_editor_requests_are_in_flight() {
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join(FILE);
    std::fs::write(
        project.path().join("app.json"),
        include_str!("../../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    let mut text = ORIGINAL.replace("Route(Cust,", "Message('Café 🍏'); Route(Cust,");
    std::fs::write(&path, &text).unwrap();
    let mut client = LspClient::spawn_zed(
        project.path(),
        json!({
            "al":{"diagnosticsTrigger":"onSave","enableCodeAnalysis":false}
        }),
    )
    .await
    .unwrap();
    let uri = client.file_uri(FILE);
    assert_eq!(client.open_file_no_wait(FILE, &text).await, 0);

    // Only the text between bars is selected. Zed keeps everything to
    // the right of the caret during deletion, typing and acceptance.
    for (selection, prefix, want, slot, parameter) in [
        (
            "SetFlag(|InvoiceReady|);",
            "Del",
            "DeliveryAllowed",
            0,
            "Ready: Boolean",
        ),
        ("CheckFlag(|false|);", "tr", "true", 0, "Ready: Boolean"),
        (
            "Route(Cust, |InvoiceReady|);",
            "Del",
            "DeliveryAllowed",
            1,
            "Allowed: Boolean",
        ),
        (
            "Route(true, |Today()|);",
            "Del",
            "DeliveryDate",
            1,
            "Due: Date",
        ),
        (
            "ReviewPosting(this.IsDelayed, |0D|);",
            "Del",
            "DeliveryDate",
            1,
            "ShipDate: Date",
        ),
        (
            "Schedule(|0D|, DeliveryDate + 1);",
            "Del",
            "DeliveryDate",
            0,
            "StartDate: Date",
        ),
        (
            "Schedule(|false|, DeliveryDate - Today());",
            "Del",
            "DeliveryAllowed",
            0,
            "Allowed: Boolean",
        ),
        (
            "Schedule(|0D|, this.IssueDate() + /* working days */ 2);",
            "Del",
            "DeliveryDate",
            0,
            "StartDate: Date",
        ),
        (
            "Schedule(|false|, StrLen(CaptionText));",
            "Del",
            "DeliveryAllowed",
            0,
            "Allowed: Boolean",
        ),
        (
            "Parts := CaptionText.Split('::', '📦', |'#'|);",
            "Deli",
            "DeliverySeparator",
            0,
            "Separators: Text",
        ),
        (
            "Flags.AddRange(true, false, InvoiceReady, |false|);",
            "Del",
            "DeliveryAllowed",
            1,
            "Values: Boolean",
        ),
        (
            "Ref.AddLoadFields(1, 2, 3, |4|);",
            "Del",
            "DeliveryColumn",
            0,
            "Fields: Integer",
        ),
    ] {
        let (call, rest) = selection.split_once('|').unwrap();
        let (old, suffix) = rest.split_once('|').unwrap();
        let initial = format!("{call}{old}{suffix}");
        assert_eq!(text.matches(&initial).count(), 1, "{selection}");
        let (line, col) = find_position(&text, &initial).unwrap();
        let start = col + call.encode_utf16().count() as u32;
        let cursor = |column| json!({"line":line,"character":column});
        let at = |column| json!({"textDocument":{"uri":uri},"position":cursor(column)});
        let end = start + old.encode_utf16().count() as u32;
        client
            .change_range_no_wait(FILE, (line, start)..(line, end), "")
            .await;
        let highlight = client
            .begin_request("textDocument/documentHighlight", at(start))
            .await
            .unwrap();
        let jump = client
            .begin_request("textDocument/definition", at(col))
            .await
            .unwrap();

        let mut pending = Vec::new();
        let mut caret = start;
        for key in prefix.chars() {
            let pos = (line, caret);
            client
                .change_range_no_wait(FILE, pos..pos, &key.to_string())
                .await;
            caret += key.len_utf16() as u32;
            let mut params = at(caret);
            params["context"] = json!({"triggerKind":1});
            pending.push(
                client
                    .begin_request("textDocument/completion", params)
                    .await
                    .unwrap(),
            );
        }
        let signature = client
            .begin_request("textDocument/signatureHelp", at(caret))
            .await
            .unwrap();
        let last = client.finish_request(pending.pop().unwrap()).await.unwrap();
        check_choices(&last, call, want);
        let labels = completion_labels(menu(&last));
        let matching: Vec<_> = labels
            .iter()
            .copied()
            .filter(|s| s.starts_with(prefix))
            .collect();
        assert_eq!(matching, [want], "{call}{prefix} gave {labels:?}");
        let help = client.finish_request(signature).await.unwrap();
        assert_eq!(help["activeParameter"], slot, "{call} {help}");
        assert!(sig_label(&help).unwrap().contains(parameter), "{help}");

        let item = menu(&last).iter().find(|s| s["label"] == want).unwrap();
        let range = json!({"start":cursor(start),"end":cursor(caret)});
        let edit = super::arguments::completion_edit(item, range);
        let typed = text.replacen(&initial, &format!("{call}{prefix}{suffix}"), 1);
        let expected = text.replacen(&initial, &format!("{call}{want}{suffix}"), 1);
        let accepted = apply_edits(&typed, std::slice::from_ref(&edit));
        assert_eq!(accepted, expected);
        client
            .change_range_no_wait(
                FILE,
                (line, start)..(line, caret),
                edit["newText"].as_str().unwrap(),
            )
            .await;
        text = accepted;
        std::fs::write(&path, &text).unwrap();
        client.notify_saved(FILE).await;
        if want != "true" {
            let def = client.definition(FILE, line, start + 1).await.unwrap();
            let (declaration, _) = find_position(&text, &format!("{want}:")).unwrap();
            assert_eq!(definition_uri(&def), Some(uri.as_str()));
            assert_eq!(definition_start_line(&def), Some(declaration));
        }
        for earlier in pending {
            let reply = client.finish_request(earlier).await.unwrap();
            check_choices(&reply, call, want);
        }
        client.finish_request(highlight).await.unwrap();
        client.finish_request(jump).await.unwrap();
    }

    let before = client.document_symbols(FILE).await;
    assert!(!before.is_empty());
    client.close_file(FILE).await;
    assert_eq!(
        client
            .open_file_no_wait(FILE, &std::fs::read_to_string(&path).unwrap())
            .await,
        0
    );
    assert_eq!(client.document_symbols(FILE).await, before);
    client.shutdown().await;
}

#[tokio::test]
async fn accepting_this_methods_checks_return_types_and_keeps_one_argument_list() {
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join(FILE);
    std::fs::write(&path, ORIGINAL).unwrap();
    let mut client = LspClient::spawn_zed(project.path(), json!({}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, ORIGINAL).await;
    let mut text = ORIGINAL.to_owned();
    for (old, typed, suffix, want) in [
        ("InvoiceReady", "this.IsS", "", "this.IsShipmentReady()"),
        ("this.IsDelayed", "this.IsS", "()", "this.IsShipmentReady"),
        (
            "this.IsDelayed",
            "this.IsS",
            " /* existing list */ ()",
            "this.IsShipmentReady",
        ),
        (
            "DeliveryAllowed",
            r#"this."Mee""#,
            "",
            r#"this."Meets ""Ready"" Criteria"()"#,
        ),
    ] {
        let call = format!("CheckFlag({old}{suffix});");
        let (line, col) = find_position(&text, &call).unwrap();
        let start = col + "CheckFlag(".len() as u32;
        let end = start + typed.len() as u32;
        client
            .change_range_no_wait(FILE, (line, start)..(line, start + old.len() as u32), typed)
            .await;
        // Zed pairs the closing quote, placing the caret just before it.
        let quoted = typed.ends_with('"');
        let items = client.completion(FILE, line, end - u32::from(quoted)).await;
        let names = completion_labels(&items);
        for wrong in [
            "IssueDate",
            "VerifyDelivery",
            "SetFlag",
            "Route",
            "CheckFlag",
        ] {
            assert!(!names.contains(&wrong), "{call} offered {wrong}: {names:?}");
        }
        let name = if quoted {
            r#"Meets "Ready" Criteria"#
        } else {
            "IsShipmentReady"
        };
        let item = items.iter().find(|item| item["label"] == name).unwrap();
        let left = start + "this.".len() as u32 + u32::from(quoted);
        let edit = crate::arguments::completion_edit(
            item,
            json!({
                "start":{"line":line,"character":left},
                "end":{"line":line,"character":end}
            }),
        );
        let replace = |value| text.replacen(&call, &format!("CheckFlag({value}{suffix});"), 1);
        let accepted = apply_edits(&replace(typed), std::slice::from_ref(&edit));
        assert_eq!(accepted, replace(want));
        client
            .change_range_no_wait(
                FILE,
                (line, left)..(line, end),
                edit["newText"].as_str().unwrap(),
            )
            .await;
        text = accepted;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn replacing_a_method_from_inside_its_name_preserves_the_surrounding_call() {
    let project = tempfile::tempdir().unwrap();
    let mut client = LspClient::spawn_zed(project.path(), json!({}))
        .await
        .unwrap();
    client.open_file_no_wait(FILE, ORIGINAL).await;
    for (marked, replacement) in [
        ("IsDel|ayed", "IsShipmentReady"),
        (r#"|"Meets ""Ready"" Criteria""#, "IsShipmentReady"),
        (r#""Meets "|"Ready"" Criteria""#, r#""IsShipmentReady""#),
        (r#""Meets ""Ready"" Cri|teria""#, r#""IsShipmentReady""#),
    ] {
        let (before, after) = marked.split_once('|').unwrap();
        let call = |name: &str| format!("/* 📦 */ CheckFlag(this.{name} /* list */ ());");
        let replace = |name: &str| ORIGINAL.replacen("CheckFlag(InvoiceReady);", &call(name), 1);
        let source = replace(&format!("{before}{after}"));
        client.change_file_no_wait(FILE, &source).await;
        let (line, col) = find_position(&source, &format!("{before}{after} /* list */")).unwrap();
        let items = client
            .completion(FILE, line, col + before.encode_utf16().count() as u32)
            .await;
        let labels = completion_labels(&items);
        assert!(
            !labels.contains(&"CheckFlag") && !labels.contains(&"Route"),
            "{marked}: {labels:?}"
        );
        let item = items
            .iter()
            .find(|i| i["label"] == "IsShipmentReady")
            .unwrap();
        let edit = &item["textEdit"];
        assert!(edit["range"].is_object(), "{marked}: {item}");
        assert_eq!(
            apply_edits(&source, std::slice::from_ref(edit)),
            replace(replacement),
            "{marked}"
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn joining_two_objects_and_undoing_keeps_rename_in_the_right_scope() {
    const DATES: &str = r#"codeunit 50110 "Dates" { var Requested: Date; procedure SetDate() begin Requested := Today(); end; } /* 📦 */ "#;
    const FLAGS: &str = r#"codeunit 50111 "Flags" { var Requested: Boolean; procedure SetFlag() begin Requested := true; end; }"#;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("app.json"),
        include_str!("../../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    let original = format!("{DATES}\r\n{FLAGS}");
    std::fs::write(project.path().join(FILE), &original).unwrap();
    let mut client = LspClient::spawn_zed(
        project.path(),
        json!({"al":{"diagnosticsTrigger":"onSave","enableCodeAnalysis":false}}),
    )
    .await
    .unwrap();
    assert_eq!(client.open_file_no_wait(FILE, &original).await, 0);
    let split = (0, DATES.encode_utf16().count() as u32);
    for (version, separator) in [(0, "\r\n"), (1, ""), (2, "\r\n")] {
        if version > 0 {
            let end = if separator.is_empty() { (1, 0) } else { split };
            client
                .change_range_no_wait(FILE, split..end, separator)
                .await;
        }
        let text = format!("{DATES}{separator}{FLAGS}");
        let (row, col) = find_position(&text, "Requested := true").unwrap();
        let (line, character) = find_position(&text, "Requested: Boolean").unwrap();
        let definition = client.definition(FILE, row, col + 1).await.unwrap();
        let target = definition.as_array().map_or(&definition, |items| &items[0]);
        assert_eq!(
            target["targetSelectionRange"]["start"],
            json!({"line":line,"character":character}),
            "version {version}"
        );
        let hover = client.hover(FILE, row, col + 1).await.unwrap();
        assert!(
            al_test_harness::hover_content(&hover)
                .unwrap()
                .contains("Requested: Boolean"),
            "{hover}"
        );
        let references = client.references(FILE, row, col + 1).await;
        assert_eq!(references.len(), 2, "{references:?}");
        let result = client.rename(FILE, row, col + 1, "Ready").await.unwrap();
        let changes = result["documentChanges"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0]["textDocument"],
            json!({"uri":client.file_uri(FILE),"version":version})
        );
        assert_eq!(
            apply_edits(&text, changes[0]["edits"].as_array().unwrap()),
            format!("{DATES}{separator}{}", FLAGS.replace("Requested", "Ready"))
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn rename_the_method_and_its_namesake_parameter_across_tab_reopens() {
    let project = super::refactors::same_name_project();
    super::refactors::rename_method_then_parameter(project.path()).await;
}

#[tokio::test]
async fn qualified_argument_keeps_the_selected_printer_after_reopen() {
    let project = super::arguments::printer_project();
    super::arguments::select_spare_printer(project.path()).await;
}
