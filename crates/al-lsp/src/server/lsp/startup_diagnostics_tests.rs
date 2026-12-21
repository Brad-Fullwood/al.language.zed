//! Tests for the diagnostics a project gets while the server starts.

use super::*;

fn ready_server() -> (LspService<AlLsp>, tower_lsp::ClientSocket) {
    let (service, socket) = LspService::new(AlLsp::new);
    service
        .inner()
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    (service, socket)
}

fn drain(mut socket: tower_lsp::ClientSocket) {
    tokio::spawn(async move {
        use futures::StreamExt;
        while socket.next().await.is_some() {}
    });
}

/// Clients send `didChangeConfiguration` once they start, mostly with the
/// settings the server already has. Such a notification keeps the compiler
/// results and schedules no project pass.
#[tokio::test]
async fn unchanged_configuration_keeps_results_and_schedules_no_pass() {
    let (service, socket) = ready_server();
    drain(socket);
    let server = service.inner();
    let settings = serde_json::json!({"diagnosticsScope": "project"});
    *server.initial_al_settings.write().await = settings.clone();
    *server.workspace.config.write().await = staged_configuration(&settings);
    let uri = Url::parse("file:///project/A.al").unwrap();
    server.semantic_diagnostic_cache.lock().await.insert(
        uri.clone(),
        diagnostics::CachedSemanticDiagnostics {
            diagnostics: vec![Diagnostic::default()],
            from_disk: false,
        },
    );
    let revision = server.workspace.generation_revision();

    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"al": settings}),
        })
        .await;

    assert!(server
        .semantic_diagnostic_cache
        .lock()
        .await
        .contains_key(&uri));
    assert_eq!(server.workspace.generation_revision(), revision);
    assert!(server.project_semantic_task.lock().await.is_none());
}

/// A changed setting still drops the compiler results and schedules a pass.
#[tokio::test]
async fn changed_configuration_drops_results_and_schedules_a_pass() {
    let (service, socket) = ready_server();
    drain(socket);
    let server = service.inner();
    let settings = serde_json::json!({"diagnosticsScope": "project"});
    *server.initial_al_settings.write().await = settings.clone();
    *server.workspace.config.write().await = staged_configuration(&settings);
    let uri = Url::parse("file:///project/A.al").unwrap();
    server.semantic_diagnostic_cache.lock().await.insert(
        uri.clone(),
        diagnostics::CachedSemanticDiagnostics {
            diagnostics: vec![Diagnostic::default()],
            from_disk: false,
        },
    );

    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"al": {"enableCodeActions": false}}),
        })
        .await;

    assert!(!server
        .semantic_diagnostic_cache
        .lock()
        .await
        .contains_key(&uri));
    assert!(server.project_semantic_task.lock().await.is_some());
}

#[test]
fn an_explicit_empty_analyzer_list_is_a_change_from_an_unset_one() {
    let unset = al_project::config::AlConfig::default();
    let empty = al_project::config::AlConfig {
        code_analyzers_set: true,
        ..unset.clone()
    };
    assert!(super::same_settings(&unset, &unset.clone()));
    assert!(!super::same_settings(&unset, &empty));
}
