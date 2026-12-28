use super::*;

#[tokio::test]
async fn watched_batch_preserves_percent_encoded_open_buffer() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let opened = root.join("Part(1).al");
    let closed = root.join("Other.al");
    let buffer = "codeunit 50100 DirtyParen\n{\n}\n";
    let other = "codeunit 50101 Recreated\n{\n}\n";
    std::fs::write(&opened, "codeunit 50100 DiskParen\n{\n}\n").unwrap();
    std::fs::write(&closed, other).unwrap();

    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(&root).unwrap());
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::from_file_path(&opened).unwrap();
    let encoded = Url::parse(&uri.as_str().replace("(1)", "%281%29")).unwrap();
    assert_ne!(encoded, uri);
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(encoded, "al".into(), 2, buffer.into()),
        })
        .await;
    let index = &server.workspace.file_index;
    assert!(index.holds_text(&opened, buffer));

    let recreated = Url::from_file_path(&closed).unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![
                FileEvent::new(uri, FileChangeType::CHANGED),
                FileEvent::new(recreated.clone(), FileChangeType::DELETED),
                FileEvent::new(recreated, FileChangeType::CREATED),
            ],
        })
        .await;
    assert!(index.holds_text(&closed, other));
    assert!(index.holds_text(&opened, buffer));
}
