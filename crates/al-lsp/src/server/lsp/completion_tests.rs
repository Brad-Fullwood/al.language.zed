//! Tests for the completion handler.

use super::*;

/// The text from the bug report: `dataclassification = ` at object level,
/// lower case, no semicolon, the fields section below. The response offered
/// 285 built-in functions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_property_value_gets_its_values_and_no_built_in_functions() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/property_value/Log.Table.al").unwrap();
    let text = "table 50101 \"Change Log\"\n{\n    Caption = 'Change Log';\n    dataclassification = \n\n    fields\n    {\n        field(1; \"Entry No.\"; Integer)\n        {\n        }\n    }\n}\n";
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text.to_string(), 1)
        .unwrap();
    al_workspace::on_document_change(&server.workspace, &uri, text);

    let response = server
        .completion(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position {
                    line: 3,
                    character: 25,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .await
        .unwrap();
    let Some(CompletionResponse::Array(items)) = response else {
        panic!("no completion list: {response:?}");
    };
    let mut labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(
        labels,
        vec![
            "AccountData",
            "CustomerContent",
            "EndUserIdentifiableInformation",
            "EndUserPseudonymousIdentifiers",
            "OrganizationIdentifiableInformation",
            "SystemMetadata",
            "ToBeClassified",
        ]
    );
}
