//! Tests for the code lens handler.

use super::*;

/// A code lens request counted references over every indexed file while it
/// held the generation read guard, so a `didChange` waited for the count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_did_change_is_accepted_while_a_code_lens_count_runs() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/code_lens_held/Held.al").unwrap();
    let text = "codeunit 50100 Held\n{\n    procedure A()\n    begin\n    end;\n}";
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text.to_string(), 1)
        .unwrap();
    al_workspace::on_document_change(&server.workspace, &uri, text);
    let hold = Arc::new(std::sync::Barrier::new(2));
    *server.code_lens_hold.lock().unwrap() = Some(Arc::clone(&hold));

    let lens = server.code_lens(CodeLensParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    let change = async {
        let started = Arc::clone(&hold);
        tokio::task::spawn_blocking(move || started.wait())
            .await
            .unwrap();
        let accepted = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            server.did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "codeunit 50100 Held\n{\n    procedure A()\n    begin\n        A();\n    end;\n}"
                        .to_string(),
                }],
            }),
        )
        .await
        .is_ok();
        let release = Arc::clone(&hold);
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        accepted
    };
    let (lenses, accepted) = tokio::join!(lens, change);
    assert!(accepted, "the didChange waited for the code lens count");
    assert!(lenses.unwrap().is_some_and(|lenses| !lenses.is_empty()));
}
