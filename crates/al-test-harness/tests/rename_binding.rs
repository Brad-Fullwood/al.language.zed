//! A rename that would change what a name refers to is refused by the language
//! server. `cli_smoke.rs` has the CLI side. The same rename used to turn this test's total from
//! 42 into 2 in code that still compiled.

use al_test_harness::{test_project_dir, LspClient};

const PROBE: &str = r#"codeunit 50110 Probe
{
    Subtype = Test;
    var
        Z: Integer;

    local procedure SetGlobal()
    begin
        Z := 40;
    end;

    [Test]
    procedure VerifyTotal()
    var
        Counter: Integer;
    begin
        SetGlobal();
        Counter := Z + 2;
        if Counter <> 42 then
            Error('Expected 42, got %1', Counter);
    end;
}
"#;

const MEANING: &str = "would change the meaning of 'Z' at Test.al:18";

/// A project that holds only [`PROBE`].
fn probe_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .unwrap();
    std::fs::write(project.path().join("Test.al"), PROBE).unwrap();
    project
}

#[tokio::test]
async fn the_language_server_refuses_a_rename_that_captures_a_global() {
    let project = probe_project();
    let mut client = LspClient::spawn(project.path()).await.unwrap();
    client.open_file("Test.al", PROBE).await;

    let uri = client.file_uri("Test.al");
    let error = client
        .raw_request(
            "textDocument/rename",
            serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": 14, "character": 9 },
                "newName": "Z"
            }),
        )
        .await
        .expect_err("the rename must be refused")
        .to_string();
    assert!(error.contains(MEANING), "{error}");

    let edit = client.rename("Test.al", 14, 9, "Total").await;
    assert!(edit.is_some(), "a free name is accepted");
    client.shutdown().await;
}
