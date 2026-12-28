use super::*;

#[tokio::test]
async fn semantic_tokens_follow_queued_open_and_change() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let uri = Url::parse("file:///proj/Tiny.Codeunit.al").unwrap();
    let open = server.did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem::new(
            uri.clone(),
            "al".into(),
            1,
            "codeunit 50101 Tiny {}".into(),
        ),
    });
    let change = server.did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier::new(uri.clone(), 2),
        content_changes: vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(0, 0), Position::new(0, 0))),
            range_length: None,
            text: "\r\n".into(),
        }],
    });

    for (mut notification, line) in [(open, 0), (change, 1)] {
        // An earlier edit is still reindexing. Poll in wire order while
        // neither notification can publish its document yet.
        let writer = server.workspace.generation_lock.write().await;
        let mut tokens = server.semantic_tokens_full(SemanticTokensParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        assert!(futures::poll!(&mut notification).is_pending());
        assert!(futures::poll!(&mut tokens).is_pending());
        drop(writer);
        notification.await;

        // The fair lock reserves the next read until we poll tokens again.
        // This catches a worker dispatched too early even if it ran late.
        assert!(server.workspace.generation_lock.try_write().is_err());
        let Some(SemanticTokensResult::Tokens(result)) = tokens.await.unwrap() else {
            panic!("missing tokens after notification for line {line}");
        };
        assert_eq!(result.data[0].delta_line, line);
    }
}
