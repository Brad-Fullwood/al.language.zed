//! The language server answers with the same positions for each of the line
//! ends of the protocol. A file with carriage returns alone was one long line
//! to the parser: no hover, definition or rename, an object that ended on row
//! 0, and a formatting edit that covered the whole file.

use al_test_harness::{test_project_dir, LspClient};

const SOURCE: &str = r#"codeunit 50104 Demo
{
    // A comment ends with its line.
    procedure First()
    var
        Total: Integer;
    begin
        Total := 1;
    end;
}
"#;

#[tokio::test]
async fn every_line_end_gives_the_same_answers() {
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .unwrap();
    let file = project.path().join("Test.al");

    let mut expected = None;
    for line_end in ["\n", "\r\n", "\r"] {
        let source = SOURCE.replace('\n', line_end);
        std::fs::write(&file, &source).unwrap();
        let mut client = LspClient::spawn(project.path()).await.unwrap();
        client.open_file("Test.al", &source).await;

        let symbols = client.document_symbols("Test.al").await;
        assert_eq!(symbols[0]["range"]["end"]["line"], 9, "{line_end:?}");
        let definition = client.definition("Test.al", 7, 9).await;
        let hover = client.hover("Test.al", 7, 9).await;
        let rename = client.rename("Test.al", 7, 9, "Sum").await;
        assert!(
            definition.is_some() && hover.is_some() && rename.is_some(),
            "{line_end:?}: {definition:?} {hover:?} {rename:?}"
        );
        let formatting = client.format("Test.al").await;
        assert!(formatting.is_empty(), "{line_end:?}: {formatting:?}");

        let answers = (symbols, definition, hover, rename);
        assert_eq!(
            &answers,
            expected.get_or_insert_with(|| answers.clone()),
            "{line_end:?}"
        );
        client.shutdown().await;
    }
}
