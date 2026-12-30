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
            compiled_buffer: None,
            deferred: None,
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

/// A trigger changes when we check a file, not the meaning of a finding.
/// Dropping the published URIs would blank the Problems panel until the next pass.
#[tokio::test]
async fn changing_the_trigger_keeps_closed_file_reports_until_the_recheck() {
    let (service, socket) = ready_server();
    drain(socket);
    let server = service.inner();
    let uri = Url::parse("file:///project/Unopened.al").unwrap();
    server
        .workspace_diagnostic_uris
        .lock()
        .await
        .insert(uri.clone());
    server.semantic_diagnostic_cache.lock().await.insert(
        uri.clone(),
        diagnostics::CachedSemanticDiagnostics {
            diagnostics: vec![Diagnostic::default()],
            compiled_buffer: None,
            deferred: None,
        },
    );
    let permit = server.project_semantic_running.lock().await;
    for trigger in ["onSave", "continuous"] {
        server
            .did_change_configuration(DidChangeConfigurationParams {
                settings: serde_json::json!({"al": {"diagnosticsTrigger": trigger}}),
            })
            .await;
        assert!(
            server.workspace_diagnostic_uris.lock().await.contains(&uri),
            "{trigger}"
        );
        assert_eq!(
            server.semantic_diagnostic_cache.lock().await[&uri]
                .diagnostics
                .len(),
            1
        );
        let scheduled = server.project_semantic_task.lock().await.take().unwrap();
        assert_eq!(scheduled.pass, ProjectPass::Refresh);
        scheduled.handle.abort();
    }
    drop(permit);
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
            compiled_buffer: None,
            deferred: None,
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

#[tokio::test]
async fn downloaded_symbols_during_initial_compile_start_one_fresh_pass() {
    let (start, ready) = watch::channel(None);
    let compiling = Arc::new(tokio::sync::Notify::new());
    let downloaded = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&compiling);
    let finish = Arc::clone(&downloaded);
    let init = async move {
        start.send_replace(Some(true));
        signal.notified().await;
        // The download completes before the compiler finishes with the old
        // symbols. The last sender is then dropped as init returns.
        start.send_replace(Some(true));
        finish.notify_one();
    };
    let mut starts = Vec::new();
    let run = run_startup_diagnostics(init, ready, |initial| {
        starts.push(initial);
        let signal = Arc::clone(&compiling);
        let finish = Arc::clone(&downloaded);
        async move {
            if initial {
                signal.notify_one();
                finish.notified().await;
            }
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .unwrap();
    assert_eq!(starts, [true, false]);
}

#[tokio::test]
async fn no_duplicate_pass_on_ordinary_startup_or_already_downloaded_symbols() {
    for notifications in [vec![false], vec![true], vec![true, true]] {
        let (start, ready) = watch::channel(None);
        for value in &notifications {
            start.send_replace(Some(*value));
        }
        let mut starts = Vec::new();
        run_startup_diagnostics(async {}, ready, |initial| {
            starts.push(initial);
            std::future::ready(())
        })
        .await;
        assert_eq!(starts, if notifications[0] { vec![true] } else { vec![] });
    }
}
