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

fn typing_call(server: &AlServer, line: &str) -> TextDocumentPositionParams {
    let uri = Url::parse("file:///test/First.Codeunit.al").unwrap();
    let text = format!(
        r#"codeunit 50100 First
{{
    procedure RunIt()
    var Enabled: Boolean; Due: Date; Cust: Record Customer; Helper: Codeunit Other;
    begin
{}
    end;
    local procedure CheckFlag(var Ready: Boolean) begin end;
    local procedure Route(Flag: Boolean; WhenDue: Date) begin end;
    local procedure Route(Recipient: Record Customer; Allow: Boolean) begin end;
    local procedure Stage(Value: Enum "Ship Stage") begin end;
}}"#,
        line.replace('|', "")
    );
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text, 1)
        .unwrap();
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri },
        position: Position {
            line: 5,
            character: line.split_once('|').unwrap().0.encode_utf16().count() as u32,
        },
    }
}

fn complete_params(point: &TextDocumentPositionParams) -> CompletionParams {
    CompletionParams {
        text_document_position: point.clone(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: None,
    }
}

fn signature_params(point: &TextDocumentPositionParams) -> SignatureHelpParams {
    SignatureHelpParams {
        text_document_position_params: point.clone(),
        work_done_progress_params: Default::default(),
        context: None,
    }
}

#[tokio::test]
async fn first_local_call_does_not_wait_for_symbol_packages() {
    for (edit, parameter, expected, absent) in [
        (
            "        CheckFlag(E|);",
            "Ready: Boolean",
            "Enabled",
            "true",
        ),
        (
            "        this.CheckFlag(|);",
            "Ready: Boolean",
            "Enabled",
            "false",
        ),
        ("        Route(Cust, |", "Allow: Boolean", "true", "Due"),
        (
            "        Route(true, D|);",
            "WhenDue: Date",
            "Due",
            "Enabled",
        ),
        (
            "        /* 📦 */ Route(En|, Due + (/* delay */ -2));",
            "Flag: Boolean",
            "Enabled",
            "Cust",
        ),
        (
            "        Route(|, 20261230D);",
            "Flag: Boolean",
            "true",
            "Cust",
        ),
    ] {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Initializing);
        let point = typing_call(server, edit);
        // Keep the ready signal withheld. A timing threshold would make the
        // same assertion unreliable on a busy host or with cached packages.
        let mut menu = std::pin::pin!(server.completion(complete_params(&point)));
        let mut signature = std::pin::pin!(server.signature_help(signature_params(&point)));
        let std::task::Poll::Ready(Ok(Some(CompletionResponse::Array(items)))) =
            futures::poll!(&mut menu)
        else {
            panic!("local completion waited or returned no list for {edit}");
        };
        let std::task::Poll::Ready(Ok(Some(help))) = futures::poll!(&mut signature) else {
            panic!("local signature waited or returned no result for {edit}");
        };
        let selected = &help.signatures[help.active_signature.unwrap_or(0) as usize];
        assert!(selected.label.contains(parameter), "{edit}: {selected:?}");
        assert!(items.iter().any(|item| item.label == expected), "{edit}");
        assert!(!items.iter().any(|item| item.label == absent), "{edit}");
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        assert_eq!(
            server.completion(complete_params(&point)).await.unwrap(),
            Some(CompletionResponse::Array(items)),
            "{edit}"
        );
        assert_eq!(
            server
                .signature_help(signature_params(&point))
                .await
                .unwrap(),
            Some(help),
            "{edit}"
        );
    }
}

#[tokio::test]
async fn startup_requests_follow_already_queued_keystrokes() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Initializing);
    let edit = "        Route(Cust, D|);";
    let point = typing_call(server, edit);
    let column = edit.find("Cust").unwrap() as u32;
    let line = point.position.line;
    let params = DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: point.text_document.uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(
                Position::new(line, column),
                Position::new(line, column + 4),
            )),
            range_length: None,
            text: "true".into(),
        }],
    };
    // Hold an earlier writer so all three requests are pending in wire
    // order. Reading directly from the document store would see Cust.
    let writer = server.workspace.generation_lock.write().await;
    let mut change = std::pin::pin!(server.did_change(params));
    let mut menu = std::pin::pin!(server.completion(complete_params(&point)));
    let mut signature = std::pin::pin!(server.signature_help(signature_params(&point)));
    assert!(futures::poll!(&mut change).is_pending());
    assert!(futures::poll!(&mut menu).is_pending());
    assert!(futures::poll!(&mut signature).is_pending());
    drop(writer);
    let ((), menu, help) = tokio::join!(change, menu, signature);
    let Some(CompletionResponse::Array(items)) = menu.unwrap() else {
        panic!("missing completion after edit");
    };
    assert!(items.iter().any(|item| item.label == "Due"));
    assert!(!items.iter().any(|item| item.label == "Enabled"));
    let help = help.unwrap().unwrap();
    assert!(help.signatures[help.active_signature.unwrap() as usize]
        .label
        .contains("WhenDue: Date"));
}

#[tokio::test]
async fn the_first_member_or_enum_argument_still_waits_for_complete_symbols() {
    for edit in [
        "        Helper.CheckFlag(|);",
        "        Cust.Validate(Name, |);",
        "        Route(Cust.Blocked = Cust.Blocked::All, |);",
        "        Route(En|, Due + Helper.Delay);",
        "        Route(En|, Due + Missing);",
        "        Cust.Name := |;",
        "        Stage(|);",
    ] {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Initializing);
        let point = typing_call(server, edit);
        let mut menu = std::pin::pin!(server.completion(complete_params(&point)));
        assert!(
            futures::poll!(&mut menu).is_pending(),
            "{edit} used a partial index"
        );
        if edit.contains("Helper.") || edit.contains("Cust.Validate") {
            let mut help = std::pin::pin!(server.signature_help(signature_params(&point)));
            assert!(
                futures::poll!(&mut help).is_pending(),
                "{edit} used local declarations"
            );
        }
    }
}
