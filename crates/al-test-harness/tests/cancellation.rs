//! `$/cancelRequest` regression tests.
//!
//! These tests exercise tower-lsp 0.20's automatic $/cancelRequest handling
//! and verify that synchronous queries remain responsive around cancellation.
//!
//! Run with:
//!   cargo test -p al-test-harness --test cancellation
//!
//! Tests are gated behind the `al-lsp` binary fixture like other E2E tests.

use al_test_harness::*;

const TEST_DOC: &str = r#"
codeunit 50100 "Cancellation Test"
{
    procedure Multiply(A: Integer; B: Integer): Integer
    begin
        exit(A * B);
    end;

    procedure Divide(A: Integer; B: Integer): Integer
    begin
        if B = 0 then
            Error('Division by zero');
        exit(A div B);
    end;
}
"#;

/// A cancellation for an unknown request ID must not disrupt the server.
#[tokio::test]
async fn cancel_non_existent_id_is_silently_ignored() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/cancel_test.al", TEST_DOC).await;

    client
        .cancel_request(99999)
        .await
        .expect("cancel notify should send");

    let symbols = client.document_symbols("src/cancel_test.al").await;
    assert!(
        !symbols.is_empty(),
        "server must remain responsive after cancelling a non-existent id"
    );

    client.shutdown().await;
}

/// Send $/cancelRequest before issuing the request with the matching ID.
/// Per tower-lsp 0.20 the cancel notification is queued; the next-issued
/// request with the matching id may resolve with a cancellation error or with
/// the result if the cancel was processed too late. Either is acceptable —
/// the contract is that the server never panics.
#[tokio::test]
async fn cancel_before_request_does_not_panic_server() {
    let mut client = LspClient::spawn(test_project_dir()).await.unwrap();
    client.open_file("src/cancel_test.al", TEST_DOC).await;

    let id = client.peek_next_request_id();
    client.cancel_request(id).await.expect("cancel notify");

    // Now issue document_symbols — its id will be `id` (the next assigned id
    // matches what we cancelled). Either it resolves normally or returns an
    // error; either way the server must not panic.
    let _ = client.try_document_symbols("src/cancel_test.al").await;

    let symbols = client.document_symbols("src/cancel_test.al").await;
    assert!(
        !symbols.is_empty(),
        "server must remain responsive after a pre-cancelled request"
    );

    client.shutdown().await;
}

const ROUTE: &str = "Route.al";

async fn open_dispatch_app(home: &std::path::Path, name: &str, id: &str) -> LspClient {
    use serde_json::json;
    use std::time::{Duration, Instant};

    let root = home.join(name);
    std::fs::create_dir(&root).unwrap();
    let manifest = json!({
        "id": id, "name": name, "publisher": "Orchard", "version": "1.0.0.0",
        "runtime": "15.0",
        "dependencies": [{
            "id": "c7917879-1cb3-4bae-8c28-0fdd6b0b84fa", "name": "Freight Rates",
            "publisher": "Orchard", "version": "2.3.0.0"
        }]
    });
    std::fs::write(root.join("app.json"), manifest.to_string()).unwrap();
    let source =
        format!("codeunit 50100 \"{name}\"\n{{\n    procedure Broken(\n    begin\n    end;\n}}\n");
    std::fs::write(root.join(ROUTE), &source).unwrap();

    let home = home.as_os_str();
    let start = Instant::now();
    let mut client = LspClient::spawn_with_env(
        &root,
        true,
        &[
            ("HOME", home),
            ("XDG_CACHE_HOME", home),
            ("XDG_CONFIG_HOME", home),
            ("XDG_DATA_HOME", home),
            ("XDG_STATE_HOME", home),
            ("PATH", home),
        ],
    )
    .await
    .unwrap();
    let indexed = start.elapsed();
    // No button selected. The harness replies with null even if the prompt
    // arrives after the first workspace/symbol response.
    let prompt = client.wait_for_prompt("From NuGet").await.unwrap();
    assert_eq!(
        prompt["message"],
        "AL project has 1 missing symbol package. app.json requests Freight Rates 2.3.0.0. Download now?"
    );

    let first = client
        .open_file_within(ROUTE, &source, Duration::from_secs(10))
        .await
        .expect("first versioned diagnostics");
    let uri = client.file_uri(ROUTE);
    let (_, publish) = client
        .drain_notifications()
        .into_iter()
        .find(|(method, params)| {
            method == "textDocument/publishDiagnostics"
                && params["uri"] == uri
                && params["version"] == 1
        })
        .expect("diagnostics for this app's open file");
    assert!(
        publish["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| { d["severity"] == 1 && d["range"]["start"]["line"] == 2 }),
        "missing error on the incomplete procedure: {publish}"
    );
    println!("{name}: spawn + index {indexed:?}, didOpen to first diagnostics {first:?}");
    client
}

async fn check_session(client: &mut LspClient, name: &str) {
    use serde_json::json;
    use std::time::Instant;

    let uri = client.file_uri(ROUTE);
    let start = Instant::now();
    let symbols = client.workspace_symbol("Dispatch").await;
    let lookup = start.elapsed();
    assert_eq!(symbols.len(), 1, "{symbols:?}");
    assert_eq!(symbols[0]["name"], name);
    assert_eq!(symbols[0]["location"]["uri"], uri);

    const ATTEMPTS: usize = 8;
    let mut cancelled = 0;
    let start = Instant::now();
    for _ in 0..ATTEMPTS {
        let reply = client
            .request_then_cancel(
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri}}),
            )
            .await
            .unwrap();
        match (reply.get("result"), reply.get("error")) {
            (Some(result), None) => {
                let symbols = result.as_array().expect("document symbols");
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0]["name"], name);
            }
            (None, Some(error)) if error["code"] == -32800 => cancelled += 1,
            _ => panic!("unexpected cancellation reply: {reply}"),
        }
    }
    let elapsed = start.elapsed();
    let symbols = client.document_symbols(ROUTE).await;
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0]["name"], name);
    println!(
        "{name}: session lookup {lookup:?}, {cancelled} cancelled, {} completed in {elapsed:?}",
        ATTEMPTS - cancelled
    );
}

/// Alternate two independent stdio sessions. Neither server changes its root.
#[tokio::test]
async fn repeated_cancellation_keeps_same_named_files_in_their_own_session() {
    let north = tempfile::tempdir().unwrap();
    let south = tempfile::tempdir().unwrap();
    let mut a = open_dispatch_app(
        north.path(),
        "North Dispatch",
        "d845ecff-714a-49aa-95d9-0db102d72c69",
    )
    .await;
    let mut b = open_dispatch_app(
        south.path(),
        "South Dispatch",
        "8f141dfc-69da-4d81-bb14-5e247851e26f",
    )
    .await;
    check_session(&mut a, "North Dispatch").await;
    check_session(&mut b, "South Dispatch").await;
    check_session(&mut a, "North Dispatch").await;
    a.shutdown().await;
    b.shutdown().await;
}

/// A real cancellation comes after the request was sent. Leave its reply
/// outstanding while the editor changes the text, then read the newest
/// outline first. Both responses must be delivered to the right caller.
#[tokio::test]
async fn cancel_in_flight_then_edit_and_read_the_new_outline_first() {
    use serde_json::json;

    let mut client = LspClient::spawn_zed(test_project_dir(), json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    let file = "src/CancelTyping.Codeunit.al";
    assert_eq!(client.open_file_no_wait(file, TEST_DOC).await, 0);
    let params = json!({"textDocument":{"uri":client.file_uri(file)}});
    let obsolete = client
        .begin_request("textDocument/documentSymbol", params.clone())
        .await
        .unwrap();
    client.cancel_request(obsolete.id()).await.unwrap();

    let (line, column) = TEST_DOC
        .lines()
        .enumerate()
        .find_map(|(line, text)| {
            text.find("Multiply")
                .map(|col| (line as u32, text[..col].encode_utf16().count() as u32))
        })
        .unwrap();
    client
        .change_range_no_wait(file, (line, column)..(line, column + 8), "Product")
        .await;
    let latest = client
        .begin_request("textDocument/documentSymbol", params)
        .await
        .unwrap();
    let symbols = client.finish_request(latest).await.unwrap();
    let names = symbol_names(symbols.as_array().unwrap());
    assert!(
        names.contains(&"Product") && names.contains(&"Divide") && !names.contains(&"Multiply"),
        "{names:?}"
    );

    // The obsolete request might have finished before cancellation arrived.
    match client.finish_request(obsolete).await {
        Ok(reply) => assert!(symbol_names(reply.as_array().unwrap()).contains(&"Divide")),
        Err(e) => assert!(e.to_string().contains("-32800"), "{e}"),
    }
    assert_eq!(
        &client.document_symbols(file).await,
        symbols.as_array().unwrap()
    );
    client.shutdown().await;
}
