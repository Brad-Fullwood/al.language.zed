//! Edit lifecycle tests — simulate real Zed editing sessions.
//!
//! Exercise Zed's incremental `textDocument/didChange` messages alongside
//! whole-buffer replacement and `textDocument/didClose`.
//!
//! These tests catch bugs that only manifest during editing (as opposed to
//! static file analysis), such as:
//! - Stale parse trees after edit
//! - Diagnostics not updating after fix
//! - Hover/completion returning pre-edit data
//! - Crash on didClose for an open file
//! - Version tracking issues
//!
//! Run with: cargo test -p al-test-harness --test edit_lifecycle -- --test-threads=1

use al_test_harness::*;

const INITIAL_CODEUNIT: &str = r#"codeunit 50100 "Edit Test"
{
    procedure HelloWorld()
    var
        Msg: Text;
    begin
        Msg := 'Hello';
        Message(Msg);
    end;
}"#;

const EDITED_CODEUNIT_ADD_PROC: &str = r#"codeunit 50100 "Edit Test"
{
    procedure HelloWorld()
    var
        Msg: Text;
    begin
        Msg := 'Hello';
        Message(Msg);
    end;

    procedure NewProcedure(Input: Text): Text
    begin
        exit(Input + ' World');
    end;
}"#;

const EDITED_CODEUNIT_SYNTAX_ERROR: &str = r#"codeunit 50100 "Edit Test"
{
    procedure HelloWorld()
    var
        Msg: Text;
    begin
        Msg := 'Hello'
        Message(Msg);
    end;
}"#;

const EDITED_CODEUNIT_RENAME_VAR: &str = r#"codeunit 50100 "Edit Test"
{
    procedure HelloWorld()
    var
        Greeting: Text;
    begin
        Greeting := 'Hello';
        Message(Greeting);
    end;
}"#;

const EMPTY_BEGIN_END: &str = r#"codeunit 50100 "Edit Test"
{
    procedure EmptyProc()
    begin
    end;
}"#;

const TABLE_AL: &str = r#"table 50100 "Edit Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Name"; Text[100]) { }
    }

    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}"#;

const TABLE_AL_ADD_FIELD: &str = r#"table 50100 "Edit Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Name"; Text[100]) { }
        field(3; "Description"; Text[250]) { }
    }

    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}"#;

#[tokio::test]
async fn test_edit_a01_change_file_updates_document_symbols() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    let symbols = client.document_symbols("src/edit_test.al").await;
    let names: Vec<&str> = symbol_names(&symbols);
    assert!(names.contains(&"HelloWorld"), "initial symbols: {names:?}");
    assert!(
        !names.contains(&"NewProcedure"),
        "NewProcedure should not exist yet"
    );

    client
        .change_file("src/edit_test.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    let symbols = client.document_symbols("src/edit_test.al").await;
    let names: Vec<&str> = symbol_names(&symbols);
    assert!(
        names.contains(&"HelloWorld"),
        "HelloWorld should still exist after edit"
    );
    assert!(
        names.contains(&"NewProcedure"),
        "NewProcedure should appear after edit: {names:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_a02_change_file_updates_hover() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client
        .change_file("src/edit_test.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    // Hover on the new procedure's parameter "Input" (line 10, col 28 zero-indexed)
    let hover = client.hover("src/edit_test.al", 10, 28).await;
    assert!(
        hover.is_some(),
        "hover should work on parameter in newly added procedure"
    );
    let hover_val = hover.unwrap();
    let content = hover_content(&hover_val).unwrap_or("");
    assert!(
        content.contains("Text"),
        "hover on Input param should show Text type: got {content}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_a03_change_file_updates_completions() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client
        .change_file("src/edit_test.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    let items = client.completion("src/edit_test.al", 7, 0).await;
    let labels: Vec<&str> = completion_labels(&items);
    assert!(
        labels.iter().any(|l| l.contains("NewProcedure")),
        "completions should include newly added procedure: {labels:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_a04_change_file_updates_semantic_tokens() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    let tokens_before = client.semantic_tokens("src/edit_test.al").await;
    let count_before = tokens_before
        .as_ref()
        .and_then(|t| t.get("data"))
        .and_then(|d| d.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    client
        .change_file("src/edit_test.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    let tokens_after = client.semantic_tokens("src/edit_test.al").await;
    let count_after = tokens_after
        .as_ref()
        .and_then(|t| t.get("data"))
        .and_then(|d| d.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    assert!(count_after > count_before,
        "semantic tokens should increase after adding code: before={count_before}, after={count_after}");

    client.shutdown().await;
}

const EDIT_FILE: &str = "src/edit_test.al";

async fn edit_client(text: &str) -> (tempfile::TempDir, LspClient) {
    // The shared example project already declares both object IDs. Open a
    // real on-disk copy by itself so AL-NC001 cannot race the first report.
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(project.path().join(EDIT_FILE), text).unwrap();
    let mut client = LspClient::spawn_zed(
        project.path(),
        serde_json::json!({"al": {
            "diagnosticsScope": "openFiles", "diagnosticsTrigger": "continuous",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false,
            "enableNativeLint": true
        }}),
    )
    .await
    .unwrap();
    assert_eq!(client.open_file_no_wait(EDIT_FILE, text).await, 0);
    (project, client)
}

/// drain_diagnostics keeps the latest report and drops its version. Check
/// the first one for the requested edit, even if another pass follows.
async fn first_report(client: &mut LspClient, version: i32) -> Vec<serde_json::Value> {
    use tokio::time::{Duration, Instant};
    let uri = client.file_uri(EDIT_FILE);
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some((method, mut params)) = client
        .next_notification(deadline.saturating_duration_since(Instant::now()))
        .await
    {
        if method == "textDocument/publishDiagnostics"
            && params["uri"] == uri
            && params["version"] == version
        {
            return serde_json::from_value(params["diagnostics"].take()).unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "no first report for {uri} v{version}"
        );
    }
    panic!("no first report for {uri} v{version}");
}

#[tokio::test]
async fn test_edit_b01_diagnostics_appear_after_introducing_error() {
    let (_project, mut client) = edit_client(INITIAL_CODEUNIT).await;
    assert!(first_report(&mut client, 0).await.is_empty());
    client
        .change_file_no_wait(EDIT_FILE, EDITED_CODEUNIT_SYNTAX_ERROR)
        .await;
    let errors = first_report(&mut client, 1).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["code"], "AL0111");
    assert_eq!(errors[0]["severity"], 1);
    assert_eq!(
        errors[0]["range"],
        serde_json::json!({
            "start": {"line": 7, "character": 8},
            "end": {"line": 7, "character": 15}
        })
    );
    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_b02_diagnostics_clear_after_fixing_error() {
    let (project, mut client) = edit_client(EMPTY_BEGIN_END).await;
    // Empty procedures no longer produce the retired AL-L001.
    assert!(first_report(&mut client, 0).await.is_empty());
    let prefix = "        /* 🐦 */ Message('ok'";
    let column = prefix.encode_utf16().count() as u32;
    let broken = client
        .change_range_no_wait(EDIT_FILE, (4, 0)..(4, 0), &format!("{prefix};\n"))
        .await;
    let errors = first_report(&mut client, broken).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["code"], "AL0104");
    assert_eq!(
        errors[0]["range"]["start"],
        serde_json::json!({"line":4,"character":column})
    );
    let cursor = (4, column);
    let fixed = client
        .change_range_no_wait(EDIT_FILE, cursor..cursor, ")")
        .await;
    // An explicit empty list is what clears the squiggle in the editor.
    let cleared = first_report(&mut client, fixed).await;
    assert!(cleared.is_empty(), "{cleared:?}");
    assert_eq!(
        std::fs::read_to_string(project.path().join(EDIT_FILE)).unwrap(),
        EMPTY_BEGIN_END
    );
    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_b03_lint_diagnostics_update_on_edit() {
    let table = TABLE_AL.replace(
        "    keys",
        "    // TODO: confirm field classification\n    keys",
    );
    let (_project, mut client) = edit_client(&table).await;
    let mut version = 0;
    // Fix one field at a time. No retired AL-L007 for the TODO, no loss
    // of the second field's warning when the first one is fixed.
    for (line, expected) in [(4, vec![4, 5]), (5, vec![5])] {
        let warnings = first_report(&mut client, version).await;
        let mut lines = Vec::new();
        for warning in warnings {
            assert_eq!(warning["code"], "AL-NL002", "{warning}");
            assert_eq!(warning["severity"], 2);
            assert_eq!(warning["source"], "al-lint");
            lines.push(warning["range"]["start"]["line"].as_u64().unwrap());
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        let field = table.lines().nth(line as usize).unwrap();
        let cursor = (
            line,
            field.strip_suffix('}').unwrap().encode_utf16().count() as u32,
        );
        version = client
            .change_range_no_wait(
                EDIT_FILE,
                cursor..cursor,
                "DataClassification = CustomerContent; ",
            )
            .await;
    }
    assert!(first_report(&mut client, version).await.is_empty());
    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_c01_close_file_does_not_crash() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;
    client.close_file("src/edit_test.al").await;

    let symbols = client.workspace_symbol("").await;
    assert!(
        !symbols.is_empty(),
        "server should still work after closing a file"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_c02_close_then_reopen_file() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();

    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;
    let symbols1 = client.document_symbols("src/edit_test.al").await;
    assert!(!symbols1.is_empty(), "should have symbols after open");

    client.close_file("src/edit_test.al").await;

    client
        .open_file("src/edit_test.al", EDITED_CODEUNIT_ADD_PROC)
        .await;
    let symbols2 = client.document_symbols("src/edit_test.al").await;
    let names: Vec<&str> = symbol_names(&symbols2);
    assert!(
        names.contains(&"NewProcedure"),
        "reopened file should reflect new content: {names:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_c03_close_one_file_other_still_works() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();

    client.open_file("src/file_a.al", INITIAL_CODEUNIT).await;
    client.open_file("src/file_b.al", TABLE_AL).await;

    client.close_file("src/file_a.al").await;

    let symbols = client.document_symbols("src/file_b.al").await;
    assert!(
        !symbols.is_empty(),
        "file_b should still have symbols after closing file_a"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_d01_edit_variable_then_hover() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client
        .change_file("src/edit_test.al", EDITED_CODEUNIT_RENAME_VAR)
        .await;

    // Hover on the renamed variable (line 6, "Greeting")
    let hover = client.hover("src/edit_test.al", 6, 10).await;
    assert!(hover.is_some(), "hover should work on renamed variable");
    let hover_val = hover.unwrap();
    let content = hover_content(&hover_val).unwrap_or("");
    assert!(
        content.contains("Text"),
        "hover on Greeting should show Text type: got {content}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_d02_add_field_then_document_symbols() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_table.al", TABLE_AL).await;

    let symbols_before = client.document_symbols("src/edit_table.al").await;

    client
        .change_file("src/edit_table.al", TABLE_AL_ADD_FIELD)
        .await;

    let symbols_after = client.document_symbols("src/edit_table.al").await;
    let names_after: Vec<&str> = symbol_names(&symbols_after);
    assert!(
        names_after.iter().any(|n| n.contains("Description")),
        "document symbols should include newly added field: {names_after:?}"
    );

    assert!(
        symbol_names(&symbols_after).len() > symbol_names(&symbols_before).len(),
        "should have more symbols after adding a field"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_d03_edit_does_not_corrupt_other_file() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();

    client.open_file("src/file_a.al", INITIAL_CODEUNIT).await;
    client.open_file("src/file_b.al", TABLE_AL).await;

    client
        .change_file("src/file_a.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    let symbols_b = client.document_symbols("src/file_b.al").await;
    let names_b: Vec<&str> = symbol_names(&symbols_b);
    assert!(
        names_b.iter().any(|n| n.contains("No.")),
        "file_b should still have its original fields: {names_b:?}"
    );
    assert!(
        !names_b.iter().any(|n| n.contains("NewProcedure")),
        "file_b should NOT have file_a's new procedure"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_e01_rapid_edits_no_crash() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/rapid.al", INITIAL_CODEUNIT).await;

    for i in 0..10 {
        let content = format!(
            r#"codeunit 50100 "Edit Test"
{{
    procedure HelloWorld()
    var
        Msg: Text;
    begin
        Msg := 'Hello edit {i}';
        Message(Msg);
    end;
}}"#
        );
        client.change_file_no_wait("src/rapid.al", &content).await;
    }

    // Final change with wait — this synchronizes against publishDiagnostics
    // for the last version, which is far more reliable on a loaded CI host
    // than a fixed 500ms sleep.
    let final_content = r#"codeunit 50100 "Edit Test"
{
    procedure HelloWorld()
    var
        Msg: Text;
    begin
        Msg := 'Hello edit final';
        Message(Msg);
    end;
}"#
    .to_string();
    client.change_file("src/rapid.al", &final_content).await;

    let symbols = client.document_symbols("src/rapid.al").await;
    assert!(
        !symbols.is_empty(),
        "server should still work after rapid edits"
    );

    let hover = client.hover("src/rapid.al", 6, 10).await;
    assert!(hover.is_some(), "hover should work after rapid edits");

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_e02_rapid_edits_final_state_correct() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/rapid.al", INITIAL_CODEUNIT).await;

    client
        .change_file_no_wait("src/rapid.al", INITIAL_CODEUNIT)
        .await;
    client
        .change_file_no_wait("src/rapid.al", EDITED_CODEUNIT_RENAME_VAR)
        .await;
    client
        .change_file("src/rapid.al", EDITED_CODEUNIT_ADD_PROC)
        .await;

    let symbols = client.document_symbols("src/rapid.al").await;
    let names: Vec<&str> = symbol_names(&symbols);
    assert!(
        names.contains(&"NewProcedure"),
        "final state should reflect last edit: {names:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_f01_folding_ranges_update_after_edit() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file(EDIT_FILE, INITIAL_CODEUNIT).await;
    let before = client.folding_ranges(EDIT_FILE).await;
    assert!(before
        .iter()
        .any(|r| r["startLine"] == 2 && r["endLine"] == 8));
    client
        .change_file_no_wait(EDIT_FILE, EDITED_CODEUNIT_ADD_PROC)
        .await;
    let after = client.folding_ranges(EDIT_FILE).await;
    assert!(
        after
            .iter()
            .any(|r| r["startLine"] == 10 && r["endLine"] == 13),
        "{after:?}"
    );
    client
        .change_file_no_wait(EDIT_FILE, INITIAL_CODEUNIT)
        .await;
    assert_eq!(client.folding_ranges(EDIT_FILE).await, before);
    client.shutdown().await;
}

#[tokio::test]
async fn global_fold_includes_an_uncommented_variable_until_undo() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    let source = r#"codeunit 50100 "Edit Test"
{
    var
        Active: Boolean;
        // Former name
        // Released: Boolean;
    procedure Work()
    begin
        Message(Format(Active));
    end;
}"#;
    client.open_file(EDIT_FILE, source).await;
    let initial = client.folding_ranges(EDIT_FILE).await;
    assert!(initial
        .iter()
        .any(|r| r["startLine"] == 2 && r["endLine"] == 3));
    client
        .change_range_no_wait(EDIT_FILE, (5, 8)..(5, 11), "")
        .await;
    let extended = client.folding_ranges(EDIT_FILE).await;
    assert!(
        extended
            .iter()
            .any(|r| r["startLine"] == 2 && r["endLine"] == 5),
        "Released is outside the var fold after uncommenting it: {extended:?}"
    );
    client
        .change_range_no_wait(EDIT_FILE, (5, 8)..(5, 8), "// ")
        .await;
    assert_eq!(client.folding_ranges(EDIT_FILE).await, initial);
    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_f02_formatting_after_edit() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();

    let unformatted = r#"codeunit 50100 "Edit Test"
{
procedure BadIndent()
begin
Message('hello');
end;
}"#;
    client.open_file("src/edit_test.al", unformatted).await;

    let edits = client.format("src/edit_test.al").await;
    assert!(
        !edits.is_empty(),
        "unformatted code should produce formatting edits"
    );

    client
        .change_file("src/edit_test.al", INITIAL_CODEUNIT)
        .await;

    let edits2 = client.format("src/edit_test.al").await;
    assert!(
        edits2.len() <= edits.len(),
        "well-formatted code should produce fewer edits: before={}, after={}",
        edits.len(),
        edits2.len()
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_g01_configuration_change_no_crash() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client
        .change_configuration(serde_json::json!({
            "al": {
                "inlayHints": {
                    "parameterNames": true,
                    "returnTypes": true
                }
            }
        }))
        .await;

    let hover = client.hover("src/edit_test.al", 2, 14).await;
    assert!(
        hover.is_some(),
        "hover should work after configuration change"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_h01_edit_to_empty_file() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client.change_file("src/edit_test.al", "").await;

    let symbols = client.document_symbols("src/edit_test.al").await;
    assert!(symbols.is_empty(), "empty file should have no symbols");

    let _hover = client.hover("src/edit_test.al", 0, 0).await;

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_h02_edit_to_invalid_al() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    client
        .change_file("src/edit_test.al", "this is not valid AL code at all!!!")
        .await;

    // Text that declares no AL object yields no object symbols, whatever error
    // recovery makes of it.
    let symbols = client.document_symbols("src/edit_test.al").await;
    assert!(
        symbols.is_empty(),
        "invalid AL declares no symbols, got: {symbols:?}"
    );

    // The stale codeunit must be gone too: a query still answering from the
    // pre-edit tree is the regression this guards.
    let hover = client.hover("src/edit_test.al", 0, 0).await;
    assert!(
        hover.is_none(),
        "hover must not answer from the replaced document, got: {hover:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_h03_edit_unicode_content() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();

    let unicode_al = r#"codeunit 50100 "Ünïcödë Test"
{
    procedure ÅäöProcessing()
    var
        Ñame: Text;
    begin
        Ñame := 'Héllo Wörld 🌍';
    end;
}"#;
    client.open_file("src/edit_test.al", unicode_al).await;

    let hover = client.hover("src/edit_test.al", 4, 10).await;
    assert!(hover.is_some(), "hover should work on unicode identifiers");

    let edited = unicode_al.replace("Héllo", "Gödel");
    client.change_file("src/edit_test.al", &edited).await;

    let hover2 = client.hover("src/edit_test.al", 4, 10).await;
    assert!(hover2.is_some(), "hover should work after unicode edit");

    client.shutdown().await;
}

#[tokio::test]
async fn test_edit_h04_many_sequential_edits() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/edit_test.al", INITIAL_CODEUNIT).await;

    for i in 0..50 {
        let content = format!(
            r#"codeunit 50100 "Edit Test"
{{
    procedure Proc{i}()
    begin
    end;
}}"#
        );
        client.change_file("src/edit_test.al", &content).await;
    }

    let symbols = client.document_symbols("src/edit_test.al").await;
    let names: Vec<&str> = symbol_names(&symbols);
    assert!(
        names.contains(&"Proc49"),
        "should see the 50th procedure: {names:?}"
    );
    assert!(
        !names.contains(&"Proc0"),
        "should NOT see earlier procedures: {names:?}"
    );

    client.shutdown().await;
}

/// A file created, edited or deleted outside the editor reaches the index
/// through `workspace/didChangeWatchedFiles`. The server registered no
/// watcher and had no handler, so after a `git checkout` every file the
/// editor did not have open kept its old contents.
#[tokio::test]
async fn files_changed_outside_the_editor_reach_the_index() {
    let project = tempfile::tempdir().expect("temp project");
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .expect("copy app.json");
    std::fs::create_dir(project.path().join("src")).expect("src");
    // `spawn` waits until workspace/symbol answers with something.
    std::fs::write(
        project.path().join("src").join("Seed.Codeunit.al"),
        "codeunit 50179 Seed\n{\n}\n",
    )
    .expect("seed");
    let mut client = LspClient::spawn(project.path()).await.unwrap();

    let found = |symbols: &[serde_json::Value], name: &str| {
        symbols
            .iter()
            .any(|symbol| symbol["name"].as_str().is_some_and(|n| n.contains(name)))
    };
    async fn wait_for(
        client: &mut LspClient,
        query: &str,
        want: impl Fn(&[serde_json::Value]) -> bool,
    ) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if want(&client.workspace_symbol(query).await) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    let path = project.path().join("src").join("OnDisk.Codeunit.al");
    std::fs::write(&path, "codeunit 50180 \"Made On Disk\"\n{\n}\n").unwrap();
    client
        .files_changed_on_disk(&[("src/OnDisk.Codeunit.al", 1)])
        .await;
    assert!(
        wait_for(&mut client, "Made On Disk", |s| found(s, "Made On Disk")).await,
        "a created file must be indexed"
    );

    std::fs::write(&path, "codeunit 50180 \"Renamed On Disk\"\n{\n}\n").unwrap();
    client
        .files_changed_on_disk(&[("src/OnDisk.Codeunit.al", 2)])
        .await;
    assert!(
        wait_for(&mut client, "On Disk", |s| found(s, "Renamed On Disk")
            && !found(s, "Made On Disk"))
        .await,
        "a changed file must be re-read"
    );

    std::fs::remove_file(&path).unwrap();
    client
        .files_changed_on_disk(&[("src/OnDisk.Codeunit.al", 3)])
        .await;
    assert!(
        wait_for(&mut client, "On Disk", |s| !found(s, "On Disk")).await,
        "a deleted file must leave the index"
    );

    // An open document's editor text is newer than the disk and must win.
    client
        .open_file(
            "src/Seed.Codeunit.al",
            "codeunit 50179 \"Seed Edited\"\n{\n}\n",
        )
        .await;
    std::fs::write(
        project.path().join("src").join("Seed.Codeunit.al"),
        "codeunit 50179 \"Seed Disk\"\n{\n}\n",
    )
    .unwrap();
    client
        .files_changed_on_disk(&[("src/Seed.Codeunit.al", 2)])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let symbols = client.workspace_symbol("Seed").await;
    assert!(
        found(&symbols, "Seed Edited") && !found(&symbols, "Seed Disk"),
        "the disk must not replace an open document: {symbols:?}"
    );

    client.shutdown().await;
}

// The real Zed keystroke test opens this same project. Change the buffer
// without writing it to disk or waiting for diagnostics at each keystroke.
const DELIVERY_FILE: &str = "src/Delivery.Codeunit.al";
const DELIVERY: &str = include_str!("../editor-e2e/arguments/src/Delivery.Codeunit.al");
// Value parameters accept both variables and the fixture's Boolean functions.
// A var parameter still requires one of the two writable variables.
const DELIVERY_FLAGS: &[&str] = &[
    "DeliveryAllowed",
    "InvoiceReady",
    "IsDelayed",
    "IsShipmentAddress",
    "IsShipmentLate",
    "IsShipmentReady",
    r#"Meets "Ready" Criteria"#,
    "false",
    "true",
];

fn delivery_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("editor-e2e/arguments");
    std::fs::create_dir(project.path().join("src")).unwrap();
    for file in ["app.json", DELIVERY_FILE, "src/DeliveryStage.Enum.al"] {
        std::fs::copy(fixture.join(file), project.path().join(file)).unwrap();
    }
    project
}

fn edit_call(old: &str, marked: &str) -> (String, u32, u32) {
    assert_eq!(DELIVERY.matches(old).count(), 1, "fixture changed: {old}");
    let text = DELIVERY.replace(old, marked);
    let (before, _) = text.split_once('|').expect("cursor marker");
    let line = before.matches('\n').count() as u32;
    let column = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
    (text.replacen('|', "", 1), line, column)
}

#[tokio::test]
async fn opening_a_folder_with_spaces_hash_and_percent_indexes_the_right_files() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("Orders #1 100% Été");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("app.json"),
        include_str!("../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    let name = "Review #1 (100%).Codeunit.al";
    std::fs::write(root.join(name), DELIVERY).unwrap();
    let mut client = LspClient::spawn(&root).await.unwrap();
    // This file has never been opened. It must come from the folder
    // specified by initialize, even when the folder contains a literal '#'.
    let symbols = client.workspace_symbol("Delivery Review").await;
    let expected = client.file_uri(name);
    assert!(
        symbols
            .iter()
            .any(|item| item["location"]["uri"] == expected),
        "{symbols:?}"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn typing_during_startup_uses_the_last_keystroke_for_both_kinds_of_help() {
    let project = delivery_project();
    let mut client = LspClient::spawn_without_index_wait(project.path(), true, &[])
        .await
        .unwrap();
    let (text, line, start) = edit_call("Route(Cust, InvoiceReady);", "Route(|Cust, D);");
    let (_, _, cursor) = edit_call("Route(Cust, InvoiceReady);", "Route(Cust, D|);");
    let mut version = client.open_file_no_wait(DELIVERY_FILE, &text).await;
    // Replace a selection and type the rest of the identifier in one burst.
    // A single request after each burst must see all four changes, even
    // while didChange is still indexing the previous character.
    for pass in 0..12 {
        let date = pass % 2 == 0;
        let keys = if date {
            ["t", "r", "u", "e"]
        } else {
            ["C", "u", "s", "t"]
        };
        for (i, key) in keys.into_iter().enumerate() {
            let at = start + i as u32;
            let end = if i == 0 { start + 4 } else { at };
            let next = client
                .change_range_no_wait(DELIVERY_FILE, (line, at)..(line, end), key)
                .await;
            assert_eq!(next, version + 1);
            version = next;
        }
        if pass % 4 < 2 {
            let menu = client.completion(DELIVERY_FILE, line, cursor).await;
            let labels = completion_labels(&menu);
            assert_eq!(
                labels.contains(&"DeliveryDate"),
                date,
                "v{version}: {labels:?}"
            );
            assert_eq!(
                labels.contains(&"DeliveryAllowed"),
                !date,
                "v{version}: {labels:?}"
            );
        } else {
            let help = client
                .signature_help(DELIVERY_FILE, line, cursor)
                .await
                .unwrap();
            let expected = if date {
                "Due: Date"
            } else {
                "Allowed: Boolean"
            };
            assert_eq!(help["activeParameter"], 1);
            assert!(
                sig_label(&help).unwrap().contains(expected),
                "v{version}: {help}"
            );
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn the_first_file_in_an_empty_project_can_be_edited_immediately() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("app.json"),
        include_str!("../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    let mut client = LspClient::spawn_with_snippets(project.path(), true)
        .await
        .unwrap();
    let (text, line, column) = edit_call("Route(Cust, InvoiceReady);", "Route(Cust, D|);");
    client.open_file("First.Codeunit.al", &text).await;
    let menu = client.completion("First.Codeunit.al", line, column).await;
    let options = completion_labels(&menu);
    assert!(options.contains(&"DeliveryAllowed"), "{options:?}");
    assert!(!options.contains(&"DeliveryDate"), "{options:?}");
    client.shutdown().await;
}

#[tokio::test]
async fn zed_incremental_typing_replaces_the_selection_then_rebinds_after_undo() {
    let project = delivery_project();
    let mut client = LspClient::spawn_with_snippets(project.path(), true)
        .await
        .unwrap();
    assert_eq!(
        client.initialize_result()["capabilities"]["textDocumentSync"]["change"],
        2
    );
    client.open_file(DELIVERY_FILE, DELIVERY).await;

    // From a Zed editing session: delete the selection, type Del, accept
    // the suggestion. The document on disk still has the original call.
    let (_, line, start) = edit_call("Route(Cust, InvoiceReady);", "Route(Cust, |InvoiceReady);");
    let (_, _, first) = edit_call("Route(Cust, InvoiceReady);", "Route(|Cust, InvoiceReady);");
    let cols = |a, b| (line, a)..(line, b);
    let width = |s: &str| s.encode_utf16().count() as u32;
    let mut version = client
        .change_range_no_wait(
            DELIVERY_FILE,
            cols(start, start + width("InvoiceReady")),
            "",
        )
        .await;
    let mut cursor = start;
    for key in ["D", "e", "l"] {
        let v = client
            .change_range_no_wait(DELIVERY_FILE, cols(cursor, cursor), key)
            .await;
        assert_eq!(v, version + 1);
        version = v;
        cursor += width(key);
        let menu = client.completion(DELIVERY_FILE, line, cursor).await;
        let mut options = completion_labels(&menu);
        options.sort_unstable();
        assert_eq!(options, DELIVERY_FLAGS);
    }
    client
        .change_range_no_wait(DELIVERY_FILE, cols(start, cursor), "DeliveryAllowed")
        .await;
    // Undo the acceptance, replace the previously entered receiver, and
    // ask again before diagnostics. Both the selection and its offset move.
    client
        .change_range_no_wait(
            DELIVERY_FILE,
            cols(start, start + width("DeliveryAllowed")),
            "Del",
        )
        .await;
    for (old, new, date) in [("Cust", "false", true), ("false", "Cust", false)] {
        client
            .change_range_no_wait(DELIVERY_FILE, cols(first, first + width(old)), new)
            .await;
        cursor = first + width(new) + width(", Del");
        let menu = client.completion(DELIVERY_FILE, line, cursor).await;
        let options = completion_labels(&menu);
        assert_eq!(options.contains(&"DeliveryDate"), date, "{options:?}");
        assert_eq!(options.contains(&"DeliveryAllowed"), !date, "{options:?}");
        let help = client
            .signature_help(DELIVERY_FILE, line, cursor)
            .await
            .unwrap();
        assert_eq!(help["activeParameter"], 1);
        assert_eq!(
            sig_label(&help).unwrap().contains("Due: Date"),
            date,
            "{help}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(project.path().join(DELIVERY_FILE)).unwrap(),
        DELIVERY
    );
    client.shutdown().await;
}

#[tokio::test]
async fn editing_the_first_argument_uses_the_unsaved_argument_to_its_right() {
    let project = delivery_project();
    let mut client = LspClient::spawn(project.path()).await.unwrap();
    client.open_file(DELIVERY_FILE, DELIVERY).await;
    let (_, line, start) = edit_call("Route(Cust, InvoiceReady);", "Route(|Cust, InvoiceReady);");
    let width = |s: &str| s.encode_utf16().count() as u32;
    // Keep the caret in the first argument while replacing only the second,
    // then delete, retype and undo. None of these changes are on disk.
    for (before, old, new, left, recipient) in [
        ("Cust, ", "InvoiceReady", "DeliveryDate", "Cu", false),
        ("Cust, DeliveryDate", "", " + 1", "Cu", false),
        ("", "Cust", "", "", false),
        ("", "", "InvoiceReady /* 📦 */", "Invoice", false),
        (
            "InvoiceReady /* 📦 */, DeliveryDate",
            " + 1",
            " - /* days */ 2 * 3",
            "Invoice",
            false,
        ),
        (
            "InvoiceReady /* 📦 */, ",
            "DeliveryDate - /* days */ 2 * 3",
            "DeliveryAllowed",
            "Invoice",
            true,
        ),
        ("", "InvoiceReady /* 📦 */", "Cust", "C", true),
        ("Cust, ", "DeliveryAllowed", "InvoiceReady", "Cu", true),
    ] {
        let from = start + width(before);
        let to = from + width(old);
        client
            .change_range_no_wait(DELIVERY_FILE, (line, from)..(line, to), new)
            .await;
        let column = start + width(left);
        let items = client.completion(DELIVERY_FILE, line, column).await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        let (expected, parameter) = if recipient {
            // AL also accepts the fixture's RecordRef by value.
            (&["Cust", "Ref"][..], "Recipient: Record Customer")
        } else {
            (DELIVERY_FLAGS, "Flag: Boolean")
        };
        assert_eq!(labels, expected, "{before}{old} -> {new}");
        let help = client
            .signature_help(DELIVERY_FILE, line, column)
            .await
            .unwrap();
        assert_eq!(help["activeParameter"], 0, "{before}{old} -> {new}");
        assert_eq!(
            help["signatures"].as_array().unwrap().len(),
            2,
            "{before}{old} -> {new}"
        );
        assert!(
            sig_label(&help).unwrap().contains(parameter),
            "{before}{old} -> {new}: {help}"
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn live_argument_completion_follows_typing_correction_and_undo() {
    let project = delivery_project();
    let mut client = LspClient::spawn_with_snippets(project.path(), true)
        .await
        .unwrap();
    client.open_file(DELIVERY_FILE, DELIVERY).await;
    let original = "Route(Cust, InvoiceReady);";

    // Only the first argument changes the target type. The cursor stays at
    // the same partly typed second argument through correction and undo.
    for (call, boolean) in [
        ("Route(Cust, |);", true),
        ("Route(Cust, D|);", true),
        ("Route(Cust, De|);", true),
        ("Route(true, De|);", false),
        ("Route(Cust, De|);", true),
        ("Route(Cust, // 😀\r\n            |);", true),
        ("Route(InvoiceReady, |);", false),
        ("Route(Cust, |DeliveryDate);", true),
        ("Route(Cust, |", true),
        ("Route(true, |", false),
        ("Route(Cust, | // choose a flag", true),
    ] {
        // Without a closing parenthesis the parser can consume the block's
        // 'end' as an argument and lose the following local declarations.
        let target = if call.ends_with(");") {
            original
        } else {
            r#"ChangeStage(Enum::"Delivery Stage"::Waiting);"#
        };
        let (text, line, column) = edit_call(target, call);
        client.change_file_no_wait(DELIVERY_FILE, &text).await;
        let items = client.completion(DELIVERY_FILE, line, column).await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        if boolean {
            assert_eq!(labels, DELIVERY_FLAGS, "{call}");
        } else {
            assert!(
                labels.contains(&"DeliveryDate") && labels.contains(&"Today"),
                "{call}: {labels:?}"
            );
            for wrong in DELIVERY_FLAGS.iter().chain(["Cust"].iter()) {
                assert!(!labels.contains(wrong), "{call}: {labels:?}");
            }
        }
        let help = client
            .signature_help(DELIVERY_FILE, line, column)
            .await
            .unwrap_or_else(|| panic!("missing signature for {call}"));
        assert_eq!(help["activeParameter"], 1, "{call}");
        assert_eq!(help["signatures"].as_array().unwrap().len(), 2, "{call}");
        let parameter = if boolean {
            "Allowed: Boolean"
        } else {
            "Due: Date"
        };
        assert!(
            sig_label(&help).unwrap().contains(parameter),
            "{call}: {help}"
        );
    }

    for (call, expected) in [
        ("SetFlag(|);", &["DeliveryAllowed", "InvoiceReady"][..]),
        ("CheckFlag(/* explain */ |);", DELIVERY_FLAGS),
    ] {
        let (text, line, column) = edit_call(original, call);
        client.change_file_no_wait(DELIVERY_FILE, &text).await;
        let items = client.completion(DELIVERY_FILE, line, column).await;
        let mut labels = completion_labels(&items);
        labels.sort_unstable();
        assert_eq!(labels, expected, "{call}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn accepting_a_completion_replaces_an_existing_argument_in_utf16_coordinates() {
    let project = delivery_project();
    let mut client = LspClient::spawn_with_snippets(project.path(), true)
        .await
        .unwrap();
    client.open_file(DELIVERY_FILE, DELIVERY).await;
    let original = r#"ChangeStage(Enum::"Delivery Stage"::Waiting);"#;
    let accepted = r#"/* 😀 */ ChangeStage(Enum::"Delivery Stage"::"Shipped Today");"#;
    for (call, label, want) in [
        (
            r#"/* 😀 */ ChangeStage("Shi|");"#,
            "Shipped Today",
            accepted,
        ),
        (r#"/* 😀 */ ChangeStage("Shi|);"#, "Shipped Today", accepted),
        (
            r#"/* 😀 */ ChangeStage(Enum::"Delivery Stage"::"Shi|");"#,
            "Shipped Today",
            accepted,
        ),
        (
            r#"/* 😀 */ ChangeStage(|Waiting);"#,
            "Shipped Today",
            accepted,
        ),
        (
            "CheckFlag(|InvoiceReady);",
            "DeliveryAllowed",
            "CheckFlag(DeliveryAllowed);",
        ),
        (r#"CheckFlag("tr|");"#, "true", "CheckFlag(true);"),
    ] {
        let (text, line, column) = edit_call(original, call);
        client.change_file_no_wait(DELIVERY_FILE, &text).await;
        let items = client.completion(DELIVERY_FILE, line, column).await;
        let item = items
            .iter()
            .find(|item| item["label"] == label)
            .unwrap_or_else(|| panic!("{call}: no {label} in {:?}", completion_labels(&items)));
        let edit = &item["textEdit"];
        let at = |edge: &str| {
            let p = &edit["range"][edge];
            assert_eq!(p["line"], line, "{call}: {item}");
            p["character"].as_u64().unwrap() as usize
        };
        let range = at("start")..at("end");
        assert!(range.start <= column as usize && range.end >= column as usize);
        let source_line = text.lines().nth(line as usize).unwrap();
        let mut units: Vec<u16> = source_line.encode_utf16().collect();
        units.splice(range, edit["newText"].as_str().unwrap().encode_utf16());
        let saved = text.replacen(source_line, &String::from_utf16(&units).unwrap(), 1);
        assert_eq!(saved, DELIVERY.replace(original, want), "{call}: {item}");
        client.change_file_no_wait(DELIVERY_FILE, &saved).await;
    }
    client.shutdown().await;
}
