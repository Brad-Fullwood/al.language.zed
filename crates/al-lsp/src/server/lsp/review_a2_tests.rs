//! Tests for the area A2 review fixes of the language server lifecycle.

use super::*;

fn project(
    root: std::path::PathBuf,
    packages_dir: std::path::PathBuf,
) -> al_project::project::AlProject {
    al_project::project::AlProject {
        root,
        app_json: al_project::project::AppManifest {
            id: "00000000-0000-0000-0000-000000000001".to_string(),
            name: "Review test".to_string(),
            publisher: "Tests".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: Vec::new(),
            application: None,
            platform: None,
            runtime: None,
        },
        packages_dir,
        packages: Vec::new(),
        server_configs: Vec::new(),
        launch_config_error: None,
    }
}

/// `al.getStatus` answers while initialization has failed.
#[tokio::test]
async fn get_status_runs_in_the_failed_state() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Failed("x".to_string()));

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        server.execute_command(ExecuteCommandParams {
            command: "al.getStatus".to_string(),
            arguments: Vec::new(),
            work_done_progress_params: Default::default(),
        }),
    )
    .await
    .expect("al.getStatus does not wait for a ready workspace");

    assert!(matches!(result, Ok(Some(_))), "{result:?}");
}

/// A key removed from the editor settings goes back to its
/// start value.
#[tokio::test]
async fn removed_setting_returns_to_its_start_value() {
    let (service, mut socket) = LspService::new(AlLsp::new);
    // Each configuration change sends notifications to the client.
    tokio::spawn(async move {
        use futures::StreamExt;
        while socket.next().await.is_some() {}
    });
    let server = service.inner();
    *server.initial_al_settings.write().await =
        serde_json::json!({"diagnosticsScope": "openFiles"});
    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::OpenFiles;
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    assert!(server.workspace.config.read().await.enable_code_actions);

    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"al": {"enableCodeActions": false}}),
        })
        .await;
    assert!(!server.workspace.config.read().await.enable_code_actions);

    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"al": {}}),
        })
        .await;
    assert!(server.workspace.config.read().await.enable_code_actions);
}

/// With no `initializationOptions`, a removed key goes back to
/// the default.
#[test]
fn staged_configuration_without_initialization_options_is_the_default() {
    let config = staged_configuration(&serde_json::Value::Null);
    assert_eq!(
        config.diagnostics_scope,
        al_project::config::DiagnosticsScope::Project
    );
    assert!(config.enable_code_actions);
}

/// The `initializationOptions` value is the baseline, not the
/// default.
#[tokio::test]
async fn removed_setting_returns_to_its_initialization_value() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    *server.initial_al_settings.write().await =
        serde_json::json!({"diagnosticsScope": "openFiles"});
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);

    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"al": {}}),
        })
        .await;
    assert_eq!(
        server.workspace.config.read().await.diagnostics_scope,
        al_project::config::DiagnosticsScope::OpenFiles
    );
}

/// After a trust change clears the package cache path, the
/// project no longer names the revoked folder.
#[tokio::test]
async fn package_reload_drops_a_revoked_package_folder() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    *server.workspace.project.write().await = Some(project(
        root.path().to_path_buf(),
        external.path().to_path_buf(),
    ));
    server.workspace.config.write().await.package_cache_path = None;

    server.reload_symbol_packages().await;

    let stored = server.workspace.project.read().await;
    let project = stored.as_ref().expect("project remains loaded");
    assert_eq!(project.packages_dir, root.path().join(".alpackages"));
    assert!(project
        .packages
        .iter()
        .all(|package| !package.starts_with(external.path())));
}

/// Shutdown aborts a pending call graph pass.
#[tokio::test]
async fn shutdown_aborts_pending_transaction_tasks() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let uri = Url::parse("file:///tmp/review/Pending.al").unwrap();
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = task.abort_handle();
    server.transaction_tasks.lock().await.insert(uri, task);

    LanguageServer::shutdown(server).await.expect("shutdown");
    tokio::task::yield_now().await;

    assert!(abort.is_finished());
    assert!(server.transaction_tasks.lock().await.is_empty());
}

/// A save removes the debounced pass for the same file.
#[tokio::test]
async fn save_removes_the_pending_debounced_pass() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let uri = Url::parse("file:///tmp/review/Saved.al").unwrap();
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = task.abort_handle();
    server.diag_tasks.lock().await.insert(uri.clone(), task);

    server
        .did_save(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: None,
        })
        .await;
    tokio::task::yield_now().await;

    assert!(!server.diag_tasks.lock().await.contains_key(&uri));
    assert!(abort.is_finished());
}

/// With `documentChanges` declared, Sort Members carries the
/// buffer version it was computed on. Without it, the edit stays in `changes`.
#[tokio::test]
async fn sort_members_edit_carries_the_buffer_version() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let uri = Url::parse("file:///tmp/review_a2_sort/Sort.al").unwrap();
    let source = "codeunit 50100 \"Sort\"\n{\n    procedure Zebra()\n    begin\n    end;\n\n    procedure Apple()\n    begin\n    end;\n}\n";
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), source.to_string(), 7)
        .unwrap();
    let sort_edit = |server: &AlServer| {
        crate::server::handlers::handle_code_action(
            server,
            &uri,
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            &[],
            None,
        )
        .unwrap_or_default()
        .into_iter()
        .find_map(|action| match action {
            CodeActionOrCommand::CodeAction(action) if action.title == "AL: Sort Members" => {
                action.edit
            }
            _ => None,
        })
        .expect("Sort Members is offered")
    };

    let unversioned = sort_edit(server);
    assert!(unversioned.document_changes.is_none());
    assert!(unversioned
        .changes
        .is_some_and(|changes| changes.contains_key(&uri)));

    server.versioned_edits.store(true, Ordering::Relaxed);
    let versioned = sort_edit(server);
    assert!(versioned.changes.is_none());
    let Some(DocumentChanges::Edits(edits)) = versioned.document_changes else {
        panic!("documentChanges holds text document edits");
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].text_document.uri, uri);
    assert_eq!(edits[0].text_document.version, Some(7));
}

/// The editor formats a document on every save. After the first save of a table
/// with a conditional `TableRelation` the next one has nothing to change.
#[tokio::test]
async fn a_second_save_of_a_formatted_document_has_no_edits() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/review_a2_format/Probe.al").unwrap();
    let source = "table 50100 Probe
{
  fields
  {
    field(1; Choice; Boolean) { }
    field(2; LinkCode; Code[20])
    {
      TableRelation = if (Choice = const(true)) Customer
      else
      if (Choice = const(false)) Vendor;
    }
    /// <summary>Example
#if not CLEAN27
#pragma warning disable AS0086
#endif
    field(3; Tracking; Text[50]) { }
  }
}
";
    let mut edits = Vec::new();
    for text in [source.to_string(), String::new()] {
        let text = match edits.pop() {
            Some(TextEdit { new_text, .. }) => new_text,
            None => text,
        };
        server.workspace.documents.open(uri.clone(), text).unwrap();
        edits = server
            .formatting(DocumentFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                options: FormattingOptions {
                    tab_size: 4,
                    insert_spaces: true,
                    ..Default::default()
                },
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap_or_default();
    }
    assert_eq!(edits, Vec::new());
    let text = server.workspace.documents.get_text(&uri).unwrap();
    assert!(text.contains("\n        /// <summary>Example\n#if not CLEAN27\n"));
    assert!(text.contains("\n            if (Choice = const(false)) Vendor;\n        }\n"));
}

/// When the members cannot be sorted, the action carries a command that shows
/// the reason. The project's symbols decide which branch is sorted.
#[tokio::test]
async fn sort_members_shows_why_a_file_cannot_be_sorted() {
    use futures::StreamExt;
    let (service, mut socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/review_a2_refusal/Sort.al").unwrap();
    let sort_action = |text: &str| {
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), text.to_string(), 1)
            .unwrap();
        crate::server::handlers::handle_code_action(
            server,
            &uri,
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            &[],
            None,
        )
        .unwrap_or_default()
        .into_iter()
        .find_map(|action| match action {
            CodeActionOrCommand::CodeAction(action) if action.title == "AL: Sort Members" => {
                Some(action)
            }
            _ => None,
        })
    };

    let broken =
        "codeunit 50100 T\n{\n    procedure Z( begin end;\n    procedure A() begin end;\n}\n";
    assert!(sort_action(broken).is_none());

    let shared =
        "codeunit 50100 T\n{\n    procedure Z() begin end;\n    procedure A() begin end; }\n";
    let action = sort_action(shared).expect("the action is offered");
    assert!(action.edit.is_none());
    let command = action.command.expect("the action has a command");
    let (result, message) = tokio::join!(
        server.execute_command(ExecuteCommandParams {
            command: command.command,
            arguments: command.arguments.unwrap_or_default(),
            work_done_progress_params: Default::default(),
        }),
        socket.next(),
    );
    result.expect("the command succeeds");
    let message = message.expect("a message for the client");
    assert_eq!(message.method(), "window/showMessage");
    assert!(
        message.params().expect("params")["message"]
            .as_str()
            .is_some_and(|text| text.contains("line 4 holds a member together with other code")),
        "{message:?}"
    );
}

/// `al.enableCodeActions` off removes every action,
/// including the object actions on a declaration line.
#[tokio::test]
async fn disabled_code_actions_offer_nothing_on_an_object_line() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    let uri = Url::parse("file:///tmp/review_a2_disabled/Sort.al").unwrap();
    let source = "codeunit 50100 \"Sort\"\n{\n    procedure Zebra()\n    begin\n    end;\n\n    procedure Apple()\n    begin\n    end;\n}\n";
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), source.to_string(), 1)
        .unwrap();
    let request = || {
        crate::server::handlers::handle_code_action(
            server,
            &uri,
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            &[],
            None,
        )
    };
    assert!(request().is_some_and(|actions| !actions.is_empty()));
    server.workspace.config.write().await.enable_code_actions = false;
    assert!(request().is_none());
}

/// A code action request scanned every indexed file on a runtime worker while
/// it held the generation read guard, so a `didChange` waited for the scan and
/// every later request waited behind that writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_did_change_is_accepted_while_a_code_action_runs() {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/review_a2_held_action/Held.al").unwrap();
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), "codeunit 50100 Held { }".to_string(), 1)
        .unwrap();
    let hold = Arc::new(std::sync::Barrier::new(2));
    *server.code_action_hold.lock().unwrap() = Some(Arc::clone(&hold));

    let action = server.code_action(CodeActionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        context: CodeActionContext::default(),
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
                    text: "codeunit 50100 Held { procedure A() begin end; }".to_string(),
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
    let (actions, accepted) = tokio::join!(action, change);
    assert!(accepted, "the didChange waited for the code action");
    assert!(
        actions.unwrap().is_none(),
        "the previous version's actions were returned"
    );
}

fn held_code_action_server() -> (LspService<AlLsp>, Url, Arc<std::sync::Barrier>) {
    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::parse("file:///tmp/review_a2_cancel_map/Held.al").unwrap();
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), "codeunit 50100 Held { }".to_string(), 1)
        .unwrap();
    let hold = Arc::new(std::sync::Barrier::new(2));
    *server.code_action_hold.lock().unwrap() = Some(Arc::clone(&hold));
    (service, uri, hold)
}

fn code_action_params(uri: &Url) -> CodeActionParams {
    CodeActionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        context: CodeActionContext::default(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

fn running_flag(server: &AlLsp, uri: &Url) -> Option<al_project::cancel::CancelFlag> {
    server.code_action_cancels.lock().unwrap().get(uri).cloned()
}

async fn barrier_wait(hold: &Arc<std::sync::Barrier>) {
    let hold = Arc::clone(hold);
    tokio::task::spawn_blocking(move || hold.wait())
        .await
        .unwrap();
}

/// A client cancel drops the request future. Its flag is set, so the scan
/// stops, and its entry leaves the map.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_code_action_sets_its_flag_and_leaves_the_map() {
    let (service, uri, hold) = held_code_action_server();
    let server = service.inner();
    {
        // `async_trait` boxes the future, so dropping it drops the request.
        let mut action = server.code_action(code_action_params(&uri));
        tokio::select! {
            _ = &mut action => panic!("the held code action finished"),
            () = barrier_wait(&hold) => {}
        }
        let flag = running_flag(server, &uri).expect("the running request is in the map");
        assert!(!flag.is_set());
        // `action` is dropped here, as a `$/cancelRequest` drops it.
        drop(action);
        assert!(flag.is_set(), "the dropped request did not set its flag");
    }
    assert!(
        running_flag(server, &uri).is_none(),
        "the dropped request kept its entry"
    );
    // Let the blocking producer finish.
    barrier_wait(&hold).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_code_action_leaves_the_map() {
    let (service, uri, _hold) = held_code_action_server();
    let server = service.inner();
    *server.code_action_hold.lock().unwrap() = None;
    server.code_action(code_action_params(&uri)).await.unwrap();
    assert!(server.code_action_cancels.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn did_close_removes_the_code_action_entry() {
    let (service, uri, hold) = held_code_action_server();
    let server = service.inner();
    let action = server.code_action(code_action_params(&uri));
    let close = async {
        barrier_wait(&hold).await;
        let flag = running_flag(server, &uri).expect("the running request is in the map");
        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            })
            .await;
        let removed = running_flag(server, &uri).is_none();
        barrier_wait(&hold).await;
        (removed, flag.is_set())
    };
    let (_, (removed, set)) = tokio::join!(action, close);
    assert!(removed, "did_close kept the code action entry");
    assert!(set, "did_close did not cancel the running code action");
}

// Stop after reading both buffers but before picking versions for the edit.
// A target edit must not acquire the newer version with the old coordinates.
#[derive(Clone, Copy, PartialEq)]
enum DuringMove {
    TypeInTable,
    ChangeOnDisk,
    PublishUnrelatedFile,
}

async fn check_pending_tooltip(versioned: bool, during: DuringMove) {
    let (service, page, hold) = held_code_action_server();
    let server = service.inner();
    server
        .versioned_edits
        .store(versioned, std::sync::atomic::Ordering::Relaxed);
    let table = page.join("Entry.Table.al").unwrap();
    let original = "table 50111 Entry { fields { field(1; Name; Text[30]) { } } }";
    let source = "page 50110 Preview {\n SourceTable = Entry;\n layout { area(Content) { field(Shown; Rec.Name) { ApplicationArea = All;\n ToolTip = 'Specifies name.';\n } } }\n}";
    for (uri, text) in [(&page, source), (&table, original)] {
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), text.into(), 1)
            .unwrap();
        server
            .workspace
            .file_index
            .add_file(uri.to_file_path().unwrap(), text.into());
    }
    if during == DuringMove::ChangeOnDisk {
        server.workspace.documents.close(&table);
    }
    let mut params = code_action_params(&page);
    let at = Position::new(3, 3);
    params.range = Range::new(at, at);
    params.context.only = Some(vec![CodeActionKind::REFACTOR]);
    let change = async {
        barrier_wait(&hold).await;
        if during == DuringMove::PublishUnrelatedFile {
            let _publication = server.workspace.generation_lock.write().await;
            server.workspace.mark_generation_changed();
            barrier_wait(&hold).await;
            return;
        }
        if during == DuringMove::ChangeOnDisk {
            server.workspace.file_index.add_file(
                table.to_file_path().unwrap(),
                format!("// saved\n\n{original}"),
            );
            server.workspace.mark_generation_changed();
            barrier_wait(&hold).await;
            return;
        }
        let accepted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            server.did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: table.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("// unsaved\n\n{original}"),
                }],
            }),
        )
        .await;
        barrier_wait(&hold).await;
        accepted.expect("editing the table waited for the page's actions");
    };
    let (result, ()) = tokio::join!(server.code_action(params.clone()), change);
    *server.code_action_hold.lock().unwrap() = None;
    let pending = serde_json::to_value(result.unwrap().unwrap()).unwrap();
    let fresh = serde_json::to_value(server.code_action(params).await.unwrap().unwrap()).unwrap();
    let moves = |action: &&serde_json::Value| {
        action["title"]
            .as_str()
            .unwrap()
            .starts_with("Move ToolTip")
    };
    let proposal = fresh
        .as_array()
        .unwrap()
        .iter()
        .find(moves)
        .expect("the next request should offer the move");
    let edits = if versioned {
        let target = proposal["edit"]["documentChanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["textDocument"]["uri"] == table.as_str())
            .unwrap();
        let version = match during {
            DuringMove::ChangeOnDisk => serde_json::Value::Null,
            DuringMove::TypeInTable => 2.into(),
            DuringMove::PublishUnrelatedFile => 1.into(),
        };
        assert_eq!(target["textDocument"]["version"], version);
        &target["edits"]
    } else {
        &proposal["edit"]["changes"][table.as_str()]
    };
    let shifted = during != DuringMove::PublishUnrelatedFile;
    assert_eq!(
        edits[0]["range"]["start"]["line"],
        if shifted { 2 } else { 0 },
        "{proposal}"
    );
    assert!(
        pending
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"]
                .as_str()
                .unwrap()
                .starts_with("Set ApplicationArea")),
        "page-only edits should remain available: {pending}"
    );
    let offered = pending.as_array().unwrap().iter().find(moves);
    if shifted {
        assert!(offered.is_none(), "stale table edit: {pending}");
    } else {
        assert_eq!(
            offered,
            Some(proposal),
            "unrelated file suppressed a valid move"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_versioned_action_never_stamps_old_ranges_with_a_new_table_version() {
    check_pending_tooltip(true, DuringMove::TypeInTable).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unversioned_action_omits_the_move_when_the_table_changes() {
    check_pending_tooltip(false, DuringMove::TypeInTable).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_actions_from_a_previous_open_of_the_same_tab_are_discarded() {
    let (service, uri, hold) = held_code_action_server();
    let server = service.inner();
    let reopen = async {
        barrier_wait(&hold).await;
        // Even the client version and text can be identical in a new session.
        server.workspace.documents.close(&uri);
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), "codeunit 50100 Held { }".into(), 1)
            .unwrap();
        barrier_wait(&hold).await;
    };
    let (result, ()) = tokio::join!(server.code_action(code_action_params(&uri)), reopen);
    assert!(
        result.unwrap().is_none(),
        "actions survived the tab that requested them"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_ignores_an_unrelated_publication() {
    check_pending_tooltip(true, DuringMove::PublishUnrelatedFile).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_discards_an_old_range_in_a_closed_file() {
    check_pending_tooltip(true, DuringMove::ChangeOnDisk).await;
}
