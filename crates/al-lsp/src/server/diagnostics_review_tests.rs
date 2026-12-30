//! Tests for the area A2 review fixes in the diagnostics publication.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tower_lsp::{LanguageServer, LspService};
use tower_service::Service;

const BROKEN: &str = "codeunit 50100 Ghost\n{\n    procedure Broken(\n    begin\n    end;\n}\n";

/// A result is cached only when the URI's open state and version
/// did not change during the pass.
#[test]
fn project_result_is_current_needs_the_same_open_state_and_version() {
    let first = (Arc::new("saved".to_owned()), 3);
    let edited = (Arc::clone(&first.0), 4);
    let reopened = (Arc::new("unsaved".to_owned()), 3);
    assert!(project_result_is_current(None, None));
    assert!(project_result_is_current(Some(&first), Some(&first)));
    assert!(!project_result_is_current(Some(&first), None));
    assert!(!project_result_is_current(None, Some(&first)));
    assert!(!project_result_is_current(Some(&first), Some(&edited)));
    assert!(!project_result_is_current(Some(&first), Some(&reopened)));
}

/// An edit is applied while a project pass waits on
/// the client to take its notifications.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_is_not_blocked_by_workspace_publish() {
    let (mut service, mut socket) = LspService::new(crate::server::AlLsp::new);
    // The reader stops taking messages while `hold` is set, so a send blocks
    // until it is released, as with a client that is slow to read.
    let hold = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let reader = tokio::spawn({
        let (hold, release) = (Arc::clone(&hold), Arc::clone(&release));
        async move {
            use futures::StreamExt;
            loop {
                while hold.load(Ordering::Acquire) {
                    release.notified().await;
                }
                if socket.next().await.is_none() {
                    break;
                }
            }
        }
    });
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .unwrap();
    let request = tower_lsp::jsonrpc::Request::build("initialize")
        .params(serde_json::json!({ "capabilities": {} }))
        .id(1)
        .finish();
    let response = service.call(request).await.unwrap().unwrap();
    assert!(response.is_ok(), "{response:?}");
    let server = service.inner();

    let uris: Vec<Url> = (0..3)
        .map(|n| Url::parse(&format!("file:///proj/Ghost{n}.Codeunit.al")).unwrap())
        .collect();
    for uri in &uris {
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), BROKEN.to_string(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, uri, BROKEN);
    }
    hold.store(true, Ordering::Release);

    let pass = tokio::spawn({
        let workspace = Arc::clone(&server.workspace);
        let client = server.client.clone();
        let cache = Arc::clone(&server.semantic_diagnostic_cache);
        let published = Arc::clone(&server.workspace_diagnostic_uris);
        let session = server.session.clone();
        async move {
            publish_workspace_diagnostics_parts(workspace, client, cache, published, None, &session)
                .await
        }
    });
    // Wait until the pass is blocked inside its sends.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.workspace.diagnostic_publication.try_lock().is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the pass did not reach its sends"
        );
        assert!(!pass.is_finished(), "the pass finished without blocking");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let edited = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server.did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uris[0].clone(),
                version: 2,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "codeunit 50100 Ghost\n{\n}\n".to_string(),
            }],
        }),
    )
    .await;

    hold.store(false, Ordering::Release);
    release.notify_one();
    assert!(
        edited.is_ok(),
        "did_change waited for the project pass's notifications"
    );
    assert_eq!(
        server.workspace.documents.get_client_version(&uris[0]),
        Some(2)
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), pass)
        .await
        .expect("the pass finishes once the client reads")
        .unwrap();
    reader.abort();
}

/// A project pass that finds the scope set to `OpenFiles` sends nothing and
/// leaves `published_uris` alone. Set back to `Project`, the same pass publishes
/// and records the open document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_pass_publishes_nothing_outside_project_scope() {
    let (mut service, mut socket) = LspService::new(crate::server::AlLsp::new);
    let hold = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let reader = tokio::spawn({
        let (hold, release) = (Arc::clone(&hold), Arc::clone(&release));
        async move {
            use futures::StreamExt;
            loop {
                while hold.load(Ordering::Acquire) {
                    release.notified().await;
                }
                if socket.next().await.is_none() {
                    break;
                }
            }
        }
    });
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .unwrap();
    let request = tower_lsp::jsonrpc::Request::build("initialize")
        .params(serde_json::json!({ "capabilities": {} }))
        .id(1)
        .finish();
    let response = service.call(request).await.unwrap().unwrap();
    assert!(response.is_ok(), "{response:?}");
    let server = service.inner();

    let uri = Url::parse("file:///proj/Ghost0.Codeunit.al").unwrap();
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), BROKEN.to_string(), 1)
        .unwrap();
    al_workspace::on_document_change(&server.workspace, &uri, BROKEN);
    let session = server.session.clone();

    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::OpenFiles;
    let published = publish_workspace_diagnostics_parts(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Arc::clone(&server.semantic_diagnostic_cache),
        Arc::clone(&server.workspace_diagnostic_uris),
        None,
        &session,
    )
    .await;
    assert!(
        !published,
        "an OpenFiles scope must not publish a project pass"
    );
    assert!(server.workspace_diagnostic_uris.lock().await.is_empty());

    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::Project;
    let published = publish_workspace_diagnostics_parts(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Arc::clone(&server.semantic_diagnostic_cache),
        Arc::clone(&server.workspace_diagnostic_uris),
        None,
        &session,
    )
    .await;
    assert!(published, "the Project scope pass publishes");
    assert!(server.workspace_diagnostic_uris.lock().await.contains(&uri));
    reader.abort();
}

fn compiler_entry(uri: &Url, code: &str) -> crate::semantic::DiagnosticEntry {
    crate::semantic::DiagnosticEntry {
        file: uri.to_file_path().unwrap(),
        line: 1,
        column: 1,
        end_line: 1,
        end_column: 2,
        severity: "Error".to_owned(),
        code: code.to_owned(),
        message: "Finding".to_owned(),
    }
}

async fn compilation_snapshot(server: &AlServer, root: &Path) -> CompilationSnapshot {
    let config = server.workspace.config.read().await.clone();
    CompilationSnapshot::read(server, root, server.workspace.package_revision(), config)
        .await
        .unwrap()
}

fn open_file(server: &AlServer, uri: &Url, text: &str) {
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text.to_owned(), 1)
        .unwrap();
    al_workspace::on_document_change(&server.workspace, uri, text);
}

#[tokio::test]
async fn stale_transaction_scheduler_cannot_cancel_a_reopened_buffers_refresh() {
    let uri = Url::parse("file:///proj/Example.al").unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    open_file(server, &uri, BROKEN);
    let previous = server.workspace.documents.get_text_arc(&uri).unwrap();
    assert!(server.workspace.documents.close(&uri));
    open_file(server, &uri, BROKEN);
    let current = server.workspace.documents.get_text_arc(&uri).unwrap();
    schedule_transaction_refresh(server, &uri, &current, 1).await;
    let pending = server.transaction_tasks.lock().await[&uri].id();
    schedule_transaction_refresh(server, &uri, &previous, 1).await;
    assert_eq!(server.transaction_tasks.lock().await[&uri].id(), pending);
}

#[tokio::test]
async fn an_old_transaction_pass_cannot_restore_a_changed_publishers_warning() {
    let uri = Url::parse("file:///proj/Subscriber.al").unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    open_file(server, &uri, BROKEN);
    let text = server.workspace.documents.get_text_arc(&uri).unwrap();
    let revision = server.workspace.generation_revision();
    server.workspace.mark_generation_changed();
    let state = server.diagnostic_publication_state();
    assert!(
        !publish_if_current(
            &server.workspace,
            &server.client,
            &state,
            &uri,
            &text,
            1,
            FilePass::Transactions(vec![], vec![Diagnostic::default()], revision),
        )
        .await
    );
    assert!(!server
        .session
        .transaction_cache
        .lock()
        .await
        .contains_key(&uri));
}

async fn file_compilation(server: &AlServer) -> FilePass {
    FilePass::Compiler(
        vec![],
        Box::new(FileCompilation {
            diagnostics: vec![Diagnostic::default()],
            project_revision: Some(server.workspace.generation_revision()),
            packages: server.workspace.package_revision(),
            config: server.workspace.config.read().await.clone(),
        }),
    )
}

#[cfg(feature = "semantic")]
#[tokio::test]
async fn late_compilations_cannot_add_obsolete_errors_to_untouched_callers() {
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    let _running = server.project_semantic_running.lock().await;
    let workspace = &server.workspace;
    {
        let mut config = workspace.config.write().await;
        config.diagnostics_scope = al_project::config::DiagnosticsScope::Project;
        config.diagnostics_trigger = al_project::config::DiagnosticsTrigger::Continuous;
        config.enable_code_analysis = true;
        config.background_code_analysis = true;
        config.code_analyzers.clear();
    }
    let dir = tempfile::tempdir().unwrap();
    let uri = |name: &str| Url::from_file_path(dir.path().join(name)).unwrap();
    let caller = uri("Closed.al");
    let open = uri("Open.al");
    let provider = uri("Prices.al");
    let call = "procedure Read() var P: Codeunit Prices; begin P.Forecast(); end;";
    workspace.file_index.add_file(
        caller.to_file_path().unwrap(),
        format!("codeunit 50101 Closed {{ {call} }}"),
    );
    open_file(
        server,
        &open,
        &format!("codeunit 50102 Opened {{ {call} }}"),
    );
    let source = "codeunit 50100 Prices\n{\n    procedure Delivery(): Integer\n    begin\n        exit(1);\n    end;\n}";
    open_file(server, &provider, source);
    let edit = |version, text| {
        server.did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier::new(provider.clone(), version),
            content_changes: vec![TextDocumentContentChangeEvent {
                text,
                range: None,
                range_length: None,
            }],
        })
    };
    let state = server.diagnostic_publication_state();
    let cache = &state.semantic_cache;
    let entries = [compiler_entry(&caller, "AL0132")];
    // An edit inside the body doesn't start another compiler pass.
    // Keep the original result for the caller in that case.
    let first = compilation_snapshot(server, dir.path()).await;
    let body = source.replace("exit(1)", "exit(2)");
    edit(2, body.clone()).await;
    assert!(first.apply(server, &entries, None).await);
    assert_eq!(cache.lock().await[&caller].diagnostics.len(), 1);
    cache.lock().await.clear();

    // Repair the public name while the compiler is running, then keep
    // typing. Only a pass that already saw the repair may answer.
    let stale = compilation_snapshot(server, dir.path()).await;
    let file = file_compilation(server).await;
    let fixed = body.replace("Delivery", "Forecast");
    edit(3, fixed.clone()).await;
    let current = compilation_snapshot(server, dir.path()).await;
    edit(4, fixed.replace("exit(2)", "exit(3)")).await;
    assert!(!stale.apply(server, &entries, None).await);
    assert!(!cache.lock().await.contains_key(&caller));
    assert!(current.apply(server, &[], None).await);
    assert!(cache.lock().await[&caller].diagnostics.is_empty());

    // A separate document check can finish even later, after the
    // replacement project pass. Its buffer and version never changed.
    let text = workspace.documents.get_text_arc(&open).unwrap();
    assert!(!publish_if_current(workspace, &server.client, &state, &open, &text, 1, file).await);
    assert!(cache.lock().await[&open].diagnostics.is_empty());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn late_file_compiles_cannot_restore_findings_after_settings_or_packages_change() {
    let temp = tempfile::tempdir().unwrap();
    let uri = Url::from_file_path(temp.path().join("Example.al")).unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    open_file(server, &uri, BROKEN);
    let text = server.workspace.documents.get_text_arc(&uri).unwrap();
    let state = server.diagnostic_publication_state();
    for settings_change in [true, false] {
        let delayed = file_compilation(server).await;
        if settings_change {
            let mut config = server.workspace.config.write().await;
            config.background_code_analysis = !config.background_code_analysis;
        } else {
            server.workspace.mark_package_generation_changed();
        }
        assert!(
            !publish_if_current(
                &server.workspace,
                &server.client,
                &state,
                &uri,
                &text,
                1,
                delayed,
            )
            .await
        );
    }
    assert!(state.semantic_cache.lock().await.is_empty());
    assert!(state.published_uris.lock().await.is_empty());
}

#[tokio::test]
async fn cached_and_live_compilations_cannot_overwrite_a_reopened_buffer() {
    let temp = tempfile::tempdir().unwrap();
    let uri = Url::from_file_path(temp.path().join("Example.al")).unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    open_file(server, &uri, BROKEN);
    let pass = compilation_snapshot(server, temp.path()).await;
    let (old_text, version) = server
        .workspace
        .documents
        .get_text_and_client_version(&uri)
        .unwrap();
    let finding = compiler_entry(&uri, "AL0118");
    assert!(server.workspace.documents.close(&uri));
    open_file(server, &uri, "codeunit 50100 New { }");
    assert!(
        !pass
            .apply(
                server,
                std::slice::from_ref(&finding),
                Some(&NativeReports::new())
            )
            .await
    );
    pass.apply(server, &[finding], None).await;
    let state = server.diagnostic_publication_state();
    assert!(
        !publish_if_current(
            &server.workspace,
            &server.client,
            &state,
            &uri,
            &old_text,
            version,
            file_compilation(server).await
        )
        .await
    );
    assert!(state.semantic_cache.lock().await.is_empty());
    assert!(state.published_uris.lock().await.is_empty());
}

#[tokio::test]
async fn replay_only_fills_gaps_and_live_compiler_can_clear_a_previous_finding() {
    let temp = tempfile::tempdir().unwrap();
    let uri = Url::from_file_path(temp.path().join("Example.al")).unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    open_file(server, &uri, BROKEN);
    let pass = compilation_snapshot(server, temp.path()).await;
    let finding = compiler_entry(&uri, "AL0118");
    assert!(
        pass.apply(
            server,
            std::slice::from_ref(&finding),
            Some(&NativeReports::new())
        )
        .await
    );
    let cache = &server.semantic_diagnostic_cache;
    assert_eq!(cache.lock().await[&uri].diagnostics.len(), 1);
    assert!(pass.apply(server, &[], None).await);
    assert!(cache.lock().await[&uri].diagnostics.is_empty());
    assert!(
        pass.apply(server, &[finding], Some(&NativeReports::new()))
            .await
    );
    assert!(cache.lock().await[&uri].diagnostics.is_empty());
}

#[tokio::test]
async fn changed_scope_or_replaced_packages_invalidate_compiler_output() {
    let temp = tempfile::tempdir().unwrap();
    let uri = Url::from_file_path(temp.path().join("Example.al")).unwrap();
    let (service, _socket) = LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::Project;
    open_file(server, &uri, BROKEN);
    let pass = compilation_snapshot(server, temp.path()).await;
    let findings = [compiler_entry(&uri, "AL0118")];
    server.workspace.mark_package_generation_changed();
    assert!(!pass.apply(server, &findings, None).await);
    let pass = compilation_snapshot(server, temp.path()).await;
    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::OpenFiles;
    assert!(!pass.apply(server, &findings, None).await);
    assert!(
        !pass
            .apply(server, &findings, Some(&NativeReports::new()))
            .await
    );
    assert!(server.semantic_diagnostic_cache.lock().await.is_empty());
}
