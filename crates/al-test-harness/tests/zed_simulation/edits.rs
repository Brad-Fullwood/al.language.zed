//! Apply the edits Zed receives against the exact buffer that produced them.

use super::refactors::{
    apply_action, cards, inventory, refactors, reports, AREA, CONVERT_PAIR, CONVERT_RECEIVE,
    RENDER, STOCK,
};
use super::{find_position, open_test_files, start_zed_client, test_project_dir};
use al_test_harness::apply_edits;
use serde_json::json;

const WRAP: &str = "AL: Wrap in region";
const DOCUMENT: &str = "Add procedure documentation";
const FILE: &str = "src/Driver.Codeunit.al";
const SOURCE: &str = "codeunit 50141 Driver
{
    procedure Deliver(Count: Integer): Boolean
    begin
        Message('🍋  %1', Count);
        exit(Count > 0);
    end;
} // fin 📦";

#[tokio::test]
async fn wrap_fixture_with_lint_enabled() {
    let mut client = start_zed_client().await;
    open_test_files(&mut client).await;
    let file = "src/WorkOrderPostTask.Codeunit.al";
    let text = std::fs::read_to_string(test_project_dir().join(file)).unwrap();
    let actions = client
        .code_actions(file, 0, text.lines().count() as u32)
        .await;
    for action in &actions {
        assert!(
            action["title"].as_str().is_some_and(|s| !s.is_empty()),
            "every code action needs a title the editor can show: {action}"
        );
        assert!(
            action.get("edit").is_some() || action.get("command").is_some(),
            "a code action must carry an edit or a command: {action}"
        );
    }
    let wrapped = apply_action(&actions, WRAP, &client.file_uri(file), 0, &text);
    assert_eq!(wrapped, format!("#region MyRegion\n{text}#endregion\n"));
    client.shutdown().await;
}

#[tokio::test]
async fn wrap_to_eof_then_fold_and_undo() {
    let mut client = start_zed_client().await;
    let uri = client.file_uri(FILE);
    for eol in ["\n", "\r\n"] {
        let text = SOURCE.replace('\n', eol);
        let ver = client.open_file_no_wait(FILE, &text).await;
        let actions = client
            .raw_request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 7, "character": "} // fin 📦".encode_utf16().count() }
                    },
                    "context": { "diagnostics": [] }
                }),
            )
            .await
            .unwrap();
        let wrapped = apply_action(actions.as_array().unwrap(), WRAP, &uri, ver, &text);
        assert_eq!(
            wrapped,
            format!("#region MyRegion{eol}{text}{eol}#endregion")
        );
        client.change_file_no_wait(FILE, &wrapped).await;
        let folds = client.folding_ranges(FILE).await;
        assert!(
            folds.iter().any(|fold| fold["kind"] == "region"
                && fold["startLine"] == 0
                && fold["endLine"] == 9),
            "{folds:?}"
        );
        client.change_file_no_wait(FILE, &text).await;
        assert!(!client
            .folding_ranges(FILE)
            .await
            .iter()
            .any(|fold| fold["startLine"] == 0 && fold["endLine"] == 9));
        let actions = client.code_actions(FILE, 2, 7).await;
        let partial = apply_action(&actions, WRAP, &uri, ver + 2, &text);
        assert_eq!(
            partial,
            text.replace(
                "    procedure",
                &format!("    #region MyRegion{eol}    procedure")
            )
            .replace("} //", &format!("    #endregion{eol}}} //"))
        );
        client.close_file(FILE).await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn document_a_procedure_and_keep_the_result_on_the_next_request() {
    let mut client = start_zed_client().await;
    let text = SOURCE.replace('\n', "\r\n");
    let version = client.open_file_no_wait(FILE, &text).await;
    let actions = client.code_actions(FILE, 2, 2).await;
    assert!(!actions.iter().any(|a| a["title"] == WRAP));
    let documented = apply_action(&actions, DOCUMENT, &client.file_uri(FILE), version, &text);
    let docs = "    /// <summary>
    /// Description for Deliver.
    /// </summary>
    /// <param name=\"Count\">Description.</param>
    /// <returns>Description of return value.</returns>
"
    .replace('\n', "\r\n");
    assert_eq!(
        documented,
        text.replacen("    procedure", &format!("{docs}    procedure"), 1)
    );
    client
        .change_range_no_wait(FILE, (2, 0)..(2, 0), &docs)
        .await;
    let (line, _) = find_position(&documented, "procedure Deliver").unwrap();
    let after = client.code_actions(FILE, line, line).await;
    assert!(!after.iter().any(|a| a["title"] == DOCUMENT), "{after:?}");
    client.shutdown().await;
}

#[tokio::test]
async fn range_format_and_format_again_preserve_the_rest_of_the_buffer() {
    let mut client = start_zed_client().await;
    let expected = SOURCE.replace('\n', "\r\n");
    let unindented = expected
        .replace("        Message", "Message")
        .replace("        exit", "exit");
    client.open_file_no_wait(FILE, &unindented).await;
    let result = client
        .raw_request(
            "textDocument/rangeFormatting",
            json!({
                "textDocument": { "uri": client.file_uri(FILE) },
                "range": {
                    "start": { "line": 4, "character": 0 },
                    "end": { "line": 5, "character": 0 }
                },
                "options": { "tabSize": 4, "insertSpaces": true }
            }),
        )
        .await
        .unwrap();
    let partial = apply_edits(&unindented, result.as_array().unwrap());
    assert_eq!(partial, expected.replace("        exit", "exit"));
    client.change_file_no_wait(FILE, &partial).await;
    let formatted = apply_edits(&partial, &client.format(FILE).await);
    assert_eq!(formatted, expected);
    client.change_file_no_wait(FILE, &formatted).await;
    assert!(client.format(FILE).await.is_empty());
    client.shutdown().await;
}

#[tokio::test]
async fn application_area_edits_just_the_current_page_through_accept_and_undo() {
    let mut client = start_zed_client().await;
    let file = "src/Cards.Page.al";
    let before = cards();
    let expected = before
        .replace(
            "    PageType = Card;\r\n    layout\r\n",
            "    ApplicationArea = All;\r\n    PageType = Card;\r\n    layout\r\n",
        )
        .replace("ApplicationArea = All; Editable", "Editable");
    let version = client.open_file_no_wait(file, &before).await;
    let uri = client.file_uri(file);
    let actions = refactors(&mut client, &uri, &before, "Editable").await;
    let changed = apply_action(&actions, AREA, &uri, version, &before);
    assert_eq!(changed, expected);
    client.change_file_no_wait(file, &changed).await;
    let after = refactors(&mut client, &uri, &changed, "Editable").await;
    assert!(after.iter().all(|a| a["title"] != AREA), "{after:?}");
    client.change_file_no_wait(file, &before).await;
    let undo = refactors(&mut client, &uri, &before, "Editable").await;
    assert_eq!(
        apply_action(&undo, AREA, &uri, version + 2, &before),
        expected
    );
    client.shutdown().await;
}

#[tokio::test]
async fn convert_every_promoted_action_in_one_versioned_edit_and_undo() {
    let mut client = start_zed_client().await;
    let file = "src/Inventory.Page.al";
    let before = inventory();
    let version = client.open_file_no_wait(file, &before).await;
    let uri = client.file_uri(file);
    let actions = refactors(&mut client, &uri, &before, "Promoted = true").await;
    let title = CONVERT_PAIR;
    let changed = apply_action(&actions, title, &uri, version, &before);
    assert_eq!(changed.matches("area(Promoted)").count(), 1);
    assert_eq!(changed.matches("actionref(").count(), 2);
    for preserved in [
        "Caption = 'Post 📦';",
        "Caption = 'Warehouse';",
        "Message('Posted');",
        "Message('Shipped');",
        r#"actionref("Post Shipment_Promoted"; "Post Shipment")"#,
        "actionref(Ship_Promoted; Ship)",
    ] {
        assert!(
            changed.contains(preserved),
            "missing {preserved:?} in {changed}"
        );
    }
    for removed in [
        "Promoted = ",
        "PromotedCategory",
        "PromotedActionCategories",
    ] {
        assert!(!changed.contains(removed), "{changed}");
    }
    assert!(!changed.replace("\r\n", "").contains('\n'));
    client.change_file_no_wait(file, &changed).await;
    let after = refactors(&mut client, &uri, &changed, "action(Ship)").await;
    assert!(after
        .iter()
        .all(|a| !a["title"].as_str().unwrap().contains("actionRef")));
    client.change_file_no_wait(file, &before).await;
    let again = refactors(&mut client, &uri, &before, "action(Ship)").await;
    assert_eq!(
        apply_action(&again, title, &uri, version + 2, &before),
        changed
    );
    client.shutdown().await;
}

#[tokio::test]
async fn promotion_in_an_extension_stays_on_its_base_group_after_the_page_changes() {
    let mut client = start_zed_client().await;
    let page = "src/Inventory.Page.al";
    let extension = "src/Stock.PageExt.al";
    let before = inventory();
    let pv = client.open_file_no_wait(page, &before).await;
    let version = client.open_file_no_wait(extension, STOCK).await;
    let uri = client.file_uri(extension);
    let offered = refactors(&mut client, &uri, STOCK, "Promoted = true").await;
    assert!(offered.iter().all(|a| a["title"] != AREA), "{offered:?}");
    let changed = apply_action(&offered, CONVERT_RECEIVE, &uri, version, STOCK);
    assert!(changed.contains("addlast(Category_Process)"), "{changed}");
    assert!(
        changed.contains("actionref(Receive_Promoted; Receive)"),
        "{changed}"
    );
    assert!(!changed.contains("area(Promoted)") && !changed.contains("Promoted ="));
    assert!(changed.contains("ApplicationArea = All;"));

    // Accept an edit in the base page without saving or changing the extension.
    let page_uri = client.file_uri(page);
    let page_actions = refactors(&mut client, &page_uri, &before, "action(Ship)").await;
    let converted = apply_action(&page_actions, CONVERT_PAIR, &page_uri, pv, &before);
    client.change_file_no_wait(page, &converted).await;
    let again = refactors(&mut client, &uri, STOCK, "action(Receive)").await;
    assert_eq!(
        apply_action(&again, CONVERT_RECEIVE, &uri, version, STOCK),
        changed
    );
    client.change_file_no_wait(extension, &changed).await;
    let after = refactors(&mut client, &uri, &changed, "action(Receive)").await;
    assert!(
        after.iter().all(|a| a["title"] != CONVERT_RECEIVE),
        "{after:?}"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn render_the_selected_report_and_undo_without_touching_the_first_report() {
    let mut client = start_zed_client().await;
    let file = "src/Print.Report.al";
    let before = reports();
    let version = client.open_file_no_wait(file, &before).await;
    let uri = client.file_uri(file);
    let actions = refactors(&mut client, &uri, &before, "ExcelLayout").await;
    let changed = apply_action(&actions, RENDER, &uri, version, &before);
    let (first, second) = changed.split_once("report 50176").unwrap();
    assert_eq!(first, before.split_once("report 50176").unwrap().0);
    assert_eq!(second.matches("LayoutFile = ").count(), 3);
    assert_eq!(second.matches("rendering").count(), 1);
    assert!(
        second.contains("Caption = 'Warehouse 📦'; DefaultRenderingLayout = WordLayout; // chosen")
    );
    assert!(second.contains("LayoutFile = './Buyer''s copy.docx';"));
    assert!(second.contains("// keep"));
    assert!(second.find("requestpage").unwrap() < second.find("rendering").unwrap());
    assert!(second.find("rendering").unwrap() < second.find("// Captions").unwrap());
    assert!(!changed.replace("\r\n", "").contains('\n'));
    assert!(changed.ends_with('}'));

    client.change_file_no_wait(file, &changed).await;
    let after = refactors(&mut client, &uri, &changed, "DefaultRenderingLayout").await;
    assert!(after.iter().all(|a| a["title"] != RENDER), "{after:?}");
    let earlier = refactors(&mut client, &uri, &changed, "RDLCLayout").await;
    let both = apply_action(&earlier, RENDER, &uri, version + 1, &changed);
    assert_eq!(both.matches("DefaultRenderingLayout").count(), 2);
    assert!(both.ends_with(second));
    client.change_file_no_wait(file, &before).await;
    let undo = refactors(&mut client, &uri, &before, "DefaultLayout").await;
    assert_eq!(
        apply_action(&undo, RENDER, &uri, version + 2, &before),
        changed
    );
    client.shutdown().await;
}

#[tokio::test]
async fn make_local_tracks_unsaved_callers_of_an_escaped_identifier() {
    const LOCAL: &str = "Make procedure local";
    let mut client = start_zed_client().await;
    let dispatcher = "src/Dispatcher.Codeunit.al";
    let invoker = "src/Invoker.Codeunit.al";
    let target = r#"namespace Test;
codeunit 50161 Dispatcher
{
    procedure "Post ""Now"""()
    begin
    end;
}
"#;
    let caller = r#"namespace Test;
codeunit 50162 Invoker
{
    trigger OnRun()
    var
        Worker: Codeunit Dispatcher;
    begin
        Worker."Post ""Now"""();
    end;
}
"#;
    let idle = caller.replace(r#"Worker."Post ""Now"""();"#, "Message('Not ready.');");
    let version = client.open_file_no_wait(dispatcher, target).await;
    client.open_file_no_wait(invoker, caller).await;
    let uri = client.file_uri(dispatcher);
    // Remove then undo the call in the other buffer, without saving it.
    for (step, buffer) in [caller, idle.as_str(), caller].into_iter().enumerate() {
        if step > 0 {
            client.change_file_no_wait(invoker, buffer).await;
        }
        let actions = refactors(&mut client, &uri, target, "procedure").await;
        assert!(
            actions.iter().any(|a| a["title"] == DOCUMENT),
            "{actions:?}"
        );
        if step == 1 {
            let updated = apply_action(&actions, LOCAL, &uri, version, target);
            assert_eq!(updated, target.replacen("procedure", "local procedure", 1));
        } else {
            assert!(
                actions.iter().all(|a| a["title"] != LOCAL),
                "step {step}: {actions:?}"
            );
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn move_tooltip_uses_each_tabs_version_and_keeps_the_tables_unsaved_changes() {
    use super::refactors::{apply_documents, lookup_page, MOVE_TIP, TIP_DATA, TIP_PAGE, TIP_TABLE};
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        test_project_dir().join("app.json"),
        dir.path().join("app.json"),
    )
    .unwrap();
    let page = lookup_page();
    std::fs::write(dir.path().join(TIP_PAGE), &page).unwrap();
    std::fs::write(dir.path().join(TIP_TABLE), TIP_DATA).unwrap();
    let mut client =
        al_test_harness::LspClient::spawn_zed(dir.path(), json!({"enableCodeAnalysis":false}))
            .await
            .unwrap();
    let p_uri = client.file_uri(TIP_PAGE);
    let t_uri = client.file_uri(TIP_TABLE);
    let pv = client.open_file_no_wait(TIP_PAGE, &page).await;
    let at = "Comment =";
    let closed = refactors(&mut client, &p_uri, &page, at).await;
    let expected_page=page.replace("ToolTip = 'Specifies the buyer''s name.',\r\n                        Comment = 'Buyer name'; ","");
    let expected_table=TIP_DATA.replace("DataClassification", "ToolTip = 'Specifies the buyer''s name.',\n                Comment = 'Buyer name';\n            DataClassification");
    assert_eq!(
        apply_documents(
            &closed,
            MOVE_TIP,
            &[(&p_uri, Some(pv), &page), (&t_uri, None, TIP_DATA)]
        ),
        [expected_page.as_str(), expected_table.as_str()]
    );

    let tv = client.open_file_no_wait(TIP_TABLE, TIP_DATA).await;
    let extra = "// 📦 Local edit\n\n";
    client
        .change_range_no_wait(TIP_TABLE, (0, 0)..(0, 0), extra)
        .await;
    let local = format!("{extra}{TIP_DATA}");
    let actions = refactors(&mut client, &p_uri, &page, at).await;
    let moved = apply_documents(
        &actions,
        MOVE_TIP,
        &[(&p_uri, Some(pv), &page), (&t_uri, Some(tv + 1), &local)],
    );
    assert_eq!(moved[0], expected_page);
    assert_eq!(moved[1], format!("{extra}{expected_table}"));
    client.change_file_no_wait(TIP_PAGE, &moved[0]).await;
    client.change_file_no_wait(TIP_TABLE, &moved[1]).await;
    let after = refactors(&mut client, &p_uri, &moved[0], "ShowMandatory").await;
    assert!(after.iter().all(|e| e["title"] != MOVE_TIP));

    // Undo the source first. A second move at this point would duplicate
    // the table label. Restoring both documents brings the action back.
    client.change_file_no_wait(TIP_PAGE, &page).await;
    let partial = refactors(&mut client, &p_uri, &page, at).await;
    assert!(partial.iter().all(|e| e["title"] != MOVE_TIP));
    client.change_file_no_wait(TIP_TABLE, &local).await;
    let again = refactors(&mut client, &p_uri, &page, at).await;
    assert_eq!(
        apply_documents(
            &again,
            MOVE_TIP,
            &[
                (&p_uri, Some(pv + 2), &page),
                (&t_uri, Some(tv + 3), &local)
            ]
        ),
        moved
    );
    client.close_file(TIP_TABLE).await;
    let closed_again = refactors(&mut client, &p_uri, &page, at).await;
    let saved = apply_documents(
        &closed_again,
        MOVE_TIP,
        &[(&p_uri, Some(pv + 2), &page), (&t_uri, None, TIP_DATA)],
    );
    assert_eq!(saved[1], expected_table);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(TIP_TABLE)).unwrap(),
        TIP_DATA
    );
    client.shutdown().await;
}
