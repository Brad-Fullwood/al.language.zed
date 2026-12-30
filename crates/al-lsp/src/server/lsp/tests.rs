//! Unit tests for the LSP server, one module per concern.

use super::*;

mod session_lifecycle_tests {
    use super::*;

    #[test]
    fn cancellation_is_shared_by_every_session_clone() {
        let session = LspSessionState::default();
        let background_task = session.clone();

        assert!(!background_task.is_cancelled());
        session.cancel();
        assert!(background_task.is_cancelled());
    }

    #[tokio::test]
    async fn language_server_shutdown_cancels_background_transport_access() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();

        assert!(!server.session.is_cancelled());
        LanguageServer::shutdown(server)
            .await
            .expect("shutdown should cancel an idle server");
        assert!(server.session.is_cancelled());
    }
}

mod symbol_package_configuration_tests {
    use super::*;

    fn project(root: std::path::PathBuf) -> al_project::project::AlProject {
        al_project::project::AlProject {
            root: root.clone(),
            app_json: al_project::project::AppManifest {
                id: "00000000-0000-0000-0000-000000000001".to_string(),
                name: "Configuration test".to_string(),
                publisher: "Tests".to_string(),
                version: "1.0.0.0".to_string(),
                dependencies: Vec::new(),
                application: None,
                platform: None,
                runtime: None,
            },
            packages_dir: root.join(".alpackages"),
            packages: Vec::new(),
            server_configs: Vec::new(),
            launch_config_error: None,
        }
    }

    #[tokio::test]
    async fn configuration_reload_replaces_package_cache_and_local_folder_paths() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("symbols-cache");
        let local = root.path().join("shared-symbols");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        *server.workspace.project.write().await = Some(project(root.path().to_path_buf()));
        // `packageCachePath` is privileged, so the trust gate needs the project
        // root to ask whether the repository is what asked for it. This one is
        // the user's own setting: the project carries no settings file.
        *server.root_uri.write().await = Some(Url::from_directory_path(root.path()).unwrap());
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        server
            .did_change_configuration(DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "al": {
                        "packageCachePath": "symbols-cache",
                        "appLocalFolderPaths": ["shared-symbols"]
                    }
                }),
            })
            .await;

        let stored = server.workspace.project.read().await;
        let project = stored.as_ref().expect("project remains loaded");
        assert_eq!(project.packages_dir, cache);
        assert!(project.packages.is_empty());
        let config = server.workspace.config.read().await;
        assert_eq!(
            config.package_cache_path.as_deref(),
            Some(std::path::Path::new("symbols-cache"))
        );
        assert_eq!(
            config.app_local_folder_paths,
            [std::path::PathBuf::from("shared-symbols")]
        );
    }

    #[tokio::test]
    async fn rejected_package_reload_retains_previous_config_project_and_symbols() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("symbols-cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("Broken.app"), b"not an app").unwrap();
        let original_project = project(root.path().to_path_buf());
        let original_packages_dir = original_project.packages_dir.clone();
        *server.workspace.project.write().await = Some(original_project);
        server
            .workspace
            .symbols
            .add_entries(&[al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Codeunit,
                id: 50_100,
                name: "Stable".to_string(),
                package: "Previous".to_string(),
                ..Default::default()
            }]);
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        server
            .did_change_configuration(DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "al": {
                        "packageCachePath": "symbols-cache"
                    }
                }),
            })
            .await;

        let project = server.workspace.project.read().await;
        assert_eq!(
            project.as_ref().unwrap().packages_dir,
            original_packages_dir
        );
        assert!(server
            .workspace
            .config
            .read()
            .await
            .package_cache_path
            .is_none());
        assert!(server.workspace.symbols.find_by_name("Stable").is_some());
    }
}

mod document_close_generation_tests {
    use super::*;

    const SAVED: &str = "table 50111 Entry { fields { field(1; Name; Text[30]) { } } }";
    const PAGE: &str = "page 50110 Preview {\nSourceTable = Entry;\nlayout { area(Content) { field(Shown; Rec.Name) { } } }\n}";

    /// Keep the only disk worker occupied until the test releases it. This
    /// lets us send a request after didClose without racing the filesystem.
    fn with_slow_disk(test: impl AsyncFnOnce(&AlLsp, Url, Url, tokio::sync::oneshot::Sender<()>)) {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (service, _socket) = LspService::new(AlLsp::new);
                let server = service.inner();
                server
                    .workspace_init_state
                    .send_replace(WorkspaceInitState::Ready);
                server.workspace.config.write().await.diagnostics_scope =
                    al_project::config::DiagnosticsScope::OpenFiles;
                let root = tempfile::tempdir().unwrap();
                let table = Url::from_file_path(root.path().join("Entry.Table.al")).unwrap();
                let page = table.join("Preview.Page.al").unwrap();
                std::fs::write(table.to_file_path().unwrap(), SAVED).unwrap();
                for (uri, text) in [
                    (&table, format!("// Discard this\n\n{SAVED}")),
                    (&page, PAGE.to_string()),
                ] {
                    server
                        .workspace
                        .documents
                        .open(uri.clone(), text.clone())
                        .unwrap();
                    server
                        .workspace
                        .file_index
                        .add_file(uri.to_file_path().unwrap(), text);
                }
                let (release, blocked) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || blocked.blocking_recv());
                test(server, table, page, release).await;
                worker.await.unwrap().unwrap();
            });
    }

    fn close(uri: &Url) -> DidCloseTextDocumentParams {
        DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        }
    }

    fn field_definition(page: Url) -> GotoDefinitionParams {
        let line = PAGE.lines().nth(2).unwrap();
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: page },
                position: Position::new(2, line.find("Name").unwrap() as u32),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    #[test]
    fn definition_after_close_points_into_the_saved_table() {
        with_slow_disk(async |server, table, page, release| {
            let mut closing = std::pin::pin!(server.did_close(close(&table)));
            assert!(futures::poll!(&mut closing).is_pending());
            assert!(!server.workspace.documents.contains(&table));
            let mut jump = std::pin::pin!(server.goto_definition(field_definition(page)));
            let first = futures::poll!(&mut jump);
            assert!(
                first.is_pending(),
                "jump used a discarded overlay: {first:?}"
            );
            release.send(()).unwrap();
            let ((), reply) = tokio::join!(closing, jump);
            let Some(GotoDefinitionResponse::Array(locations)) = reply.unwrap() else {
                panic!("no field definition in the saved table")
            };
            assert_eq!(locations[0].uri, table);
            assert_eq!(locations[0].range.start.line, 0);
        });
    }

    #[test]
    fn editing_the_page_while_its_table_closes_invalidates_only_the_old_request() {
        with_slow_disk(async |server, table, page, release| {
            let mut closing = std::pin::pin!(server.did_close(close(&table)));
            assert!(futures::poll!(&mut closing).is_pending());
            assert!(!server.with_restored_target(&table, || true));
            assert!(server.with_restored_target(&page, || true));

            let mut actions = std::pin::pin!(server.code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: page.clone() },
                range: Range::default(),
                context: CodeActionContext::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }));
            assert!(futures::poll!(&mut actions).is_pending());
            let mut lenses = std::pin::pin!(server.code_lens(CodeLensParams {
                text_document: TextDocumentIdentifier { uri: page.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }));
            assert!(futures::poll!(&mut lenses).is_pending());
            // Hover, completion, parameter tips and inlay hints share this
            // snapshot. None may observe the discarded table declaration.
            let mut snapshot = std::pin::pin!(server.snapshot_after_ready(&page));
            assert!(futures::poll!(&mut snapshot).is_pending());
            let mut clicks: Vec<_> = [
                "al.findReferences",
                "al.showSubscribers",
                "al.showEventSource",
            ]
            .into_iter()
            .map(|command| {
                server.execute_command(ExecuteCommandParams {
                    command: command.to_owned(),
                    arguments: vec![serde_json::json!({
                        "uri": page,
                        "position": { "line": 2, "character": 2 },
                    })],
                    work_done_progress_params: Default::default(),
                })
            })
            .collect();
            for click in &mut clicks {
                assert!(futures::poll!(click).is_pending());
            }
            assert!(!server
                .code_action_cancels
                .lock()
                .unwrap()
                .contains_key(&page));
            assert!(server.workspace.generation_lock.try_write().is_ok());
            // Let the edit use the blocking worker, without resuming the
            // close future to publish the result of its disk read.
            release.send(()).unwrap();
            server
                .did_change(DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier {
                        uri: page.clone(),
                        version: 1,
                    },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        text: format!("// next edit\n{PAGE}"),
                        range: None,
                        range_length: None,
                    }],
                })
                .await;
            // The new outline is local to the page and can still be served.
            let outline = server.document_symbol(DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri: page.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            });
            let symbols = tokio::time::timeout(std::time::Duration::from_secs(5), outline)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let json = serde_json::to_value(symbols).unwrap();
            assert_eq!(json[0]["name"], "Preview");
            let ((), reply, counts) = tokio::join!(closing, actions, lenses);
            assert_eq!(reply.unwrap_err().code, content_modified_error().code);
            assert_eq!(counts.unwrap_err().code, content_modified_error().code);
            assert_eq!(
                snapshot.await.unwrap_err().code,
                content_modified_error().code
            );
            for click in clicks {
                let target = tokio::time::timeout(std::time::Duration::from_secs(5), click)
                    .await
                    .expect("a stale lens click should not try to open a location");
                assert_eq!(target.unwrap_err().code, content_modified_error().code);
            }
            assert!(server.with_restored_target(&table, || true));
        });
    }

    #[test]
    fn an_older_restore_cannot_overwrite_a_reopened_and_closed_table() {
        with_slow_disk(async |server, table, page, release| {
            let mut first = std::pin::pin!(server.did_close(close(&table)));
            assert!(futures::poll!(&mut first).is_pending());
            release.send(()).unwrap();
            // Drain the read, leaving the first close suspended before publication.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            server
                .did_open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: table.clone(),
                        language_id: "al".into(),
                        version: 0,
                        text: format!("// Reopened\n{SAVED}"),
                    },
                })
                .await;
            let Some(GotoDefinitionResponse::Array(locations)) = server
                .goto_definition(field_definition(page))
                .await
                .unwrap()
            else {
                panic!("reopening failed to supersede the first restore")
            };
            assert_eq!(locations[0].range.start.line, 1);
            let newer = format!("// New saved version\n{SAVED}");
            let path = table.to_file_path().unwrap();
            std::fs::write(&path, &newer).unwrap();
            server.did_close(close(&table)).await;
            first.await;
            assert_eq!(
                server.workspace.file_index.get_content(&path).as_deref(),
                Some(newer.as_str())
            );
        });
    }

    #[test]
    fn a_disk_update_published_during_close_wins_over_the_older_read() {
        with_slow_disk(async |server, table, _page, release| {
            let mut closing = std::pin::pin!(server.did_close(close(&table)));
            assert!(futures::poll!(&mut closing).is_pending());
            release.send(()).unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            let path = table.to_file_path().unwrap();
            let saved = format!("// Newer on disk\n{SAVED}");
            std::fs::write(&path, &saved).unwrap();
            let workspace = &server.workspace;
            let staged = al_workspace::stage_disk_changes(workspace, vec![(path.clone(), false)]);
            {
                let _publication = workspace.generation_lock.write().await;
                assert_eq!(
                    al_workspace::apply_staged_disk_changes(workspace, staged),
                    1
                );
            }
            let published = workspace.file_index.cached_parse_entry(&path).unwrap();
            closing.await;
            let current = workspace.file_index.cached_parse_entry(&path).unwrap();
            assert_eq!(current.0, saved);
            assert!(
                Arc::ptr_eq(&published, &current),
                "rebuilt the watcher's parse"
            );
        });
    }

    #[tokio::test]
    async fn closing_matching_text_keeps_the_index_and_tracks_a_newly_saved_file() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let ws = &server.workspace;
        ws.config.write().await.diagnostics_scope = al_project::config::DiagnosticsScope::OpenFiles;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Entry.Table.al");
        let uri = Url::from_file_path(&path).unwrap();
        ws.documents.open(uri.clone(), SAVED.to_owned()).unwrap();
        al_workspace::on_document_change(ws, &uri, SAVED);
        let parse = ws.file_index.cached_parse_entry(&path).unwrap();
        let outline = ws.file_index.cached_symbol_entry(&path).unwrap();
        let graph = ws.get_or_build_call_graph().unwrap().0;
        assert!(ws.call_graph_is_current());
        // A new editor file now exists on disk but the watcher hasn't run.
        std::fs::write(&path, SAVED).unwrap();
        server.did_close(close(&uri)).await;
        assert!(
            Arc::ptr_eq(&parse, &ws.file_index.cached_parse_entry(&path).unwrap()),
            "reparsed unchanged text"
        );
        assert!(Arc::ptr_eq(
            &outline,
            &ws.file_index.cached_symbol_entry(&path).unwrap()
        ));
        assert!(ws.call_graph_is_current(), "discarded the call graph");
        assert!(Arc::ptr_eq(
            &graph,
            &ws.get_or_build_call_graph().unwrap().0
        ));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            ws.file_index.incremental_scan(root.path()).unwrap().removed,
            vec![path]
        );
    }

    #[tokio::test]
    async fn closing_with_the_same_text_but_another_encoding_records_the_disk_encoding() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let ws = &server.workspace;
        ws.config.write().await.diagnostics_scope = al_project::config::DiagnosticsScope::OpenFiles;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Entry.Table.al");
        let uri = Url::from_file_path(&path).unwrap();
        ws.documents.open(uri.clone(), SAVED.to_owned()).unwrap();
        al_workspace::on_document_change(ws, &uri, SAVED);
        let utf16: Vec<u8> = "\u{feff}"
            .encode_utf16()
            .chain(SAVED.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&path, utf16).unwrap();
        let disk = al_source::file_index::read_source(&path).unwrap().unwrap();
        assert!(!ws.file_index.holds_source(&path, &disk));
        server.did_close(close(&uri)).await;
        assert!(ws.file_index.holds_source(&path, &disk));
    }

    #[tokio::test]
    async fn close_restores_saved_source_instead_of_leaving_unsaved_overlay() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::OpenFiles;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Saved.al");
        let saved = r#"codeunit 50100 "Saved" { }"#;
        let unsaved = r#"codeunit 50100 "Unsaved" { }"#;
        std::fs::write(&path, saved).unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        server
            .workspace
            .documents
            .open(uri.clone(), unsaved.to_string())
            .unwrap();
        server
            .workspace
            .file_index
            .add_file(path.clone(), unsaved.to_string());

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            })
            .await;

        assert_eq!(
            server.workspace.file_index.get_content(&path).as_deref(),
            Some(saved)
        );
        assert!(server
            .workspace
            .file_index
            .find_by_object_name("Saved")
            .is_some());
        assert!(server
            .workspace
            .file_index
            .find_by_object_name("Unsaved")
            .is_none());
    }

    #[tokio::test]
    async fn close_removes_a_never_saved_transient_document() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::OpenFiles;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Transient.al");
        let uri = Url::from_file_path(&path).unwrap();
        let text = r#"codeunit 50100 "Transient" { }"#;
        server
            .workspace
            .documents
            .open(uri.clone(), text.to_string())
            .unwrap();
        server
            .workspace
            .file_index
            .add_file(path.clone(), text.to_string());

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            })
            .await;

        assert!(server.workspace.file_index.get_content(&path).is_none());
        assert!(server
            .workspace
            .file_index
            .find_by_object_name("Transient")
            .is_none());
    }

    /// A package source file under the virtual file cache is on disk, and a
    /// close does not read it into the workspace file index.
    #[tokio::test]
    async fn close_of_a_package_source_file_does_not_index_it() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let package_dir = al_symbols::virtual_file::cache_dir()
            .join(format!("close-test-{}", std::process::id()));
        std::fs::create_dir_all(&package_dir).unwrap();
        let path = package_dir.join("Customer.Table.al");
        let text = r#"table 18 "Package Customer" { }"#;
        std::fs::write(&path, text).unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        server
            .workspace
            .documents
            .open(uri.clone(), text.to_string())
            .unwrap();

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            })
            .await;
        let indexed = server.workspace.file_index.get_content(&path);
        std::fs::remove_dir_all(&package_dir).unwrap();

        assert!(indexed.is_none());
        assert!(server
            .workspace
            .file_index
            .find_by_object_name("Package Customer")
            .is_none());
    }

    /// Open `text` over a saved file in a project scoped server, apply
    /// `edit` as a full change when given, close it, and say whether the
    /// close scheduled a whole project analysis.
    async fn close_schedules_project_analysis(text: &str, edit: Option<&str>) -> bool {
        close_schedules_project_analysis_over(Some(SAVED_CODEUNIT), text, edit).await
    }

    /// As above, with the index holding `indexed` for the file when the
    /// editor opens it, or nothing for `None`.
    async fn close_schedules_project_analysis_over(
        indexed: Option<&str>,
        text: &str,
        edit: Option<&str>,
    ) -> bool {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Saved.Codeunit.al");
        std::fs::write(&path, SAVED_CODEUNIT).unwrap();
        if let Some(indexed) = indexed {
            server
                .workspace
                .file_index
                .add_file(path.clone(), indexed.to_string());
        }
        let uri = Url::from_file_path(&path).unwrap();
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "al".to_string(),
                    version: 1,
                    text: text.to_string(),
                },
            })
            .await;
        if let Some(edit) = edit {
            server
                .workspace
                .documents
                .apply_versioned_changes_and_get(
                    &uri,
                    2,
                    &[al_source::documents::TextChange {
                        range: None,
                        text: edit.to_string(),
                    }],
                )
                .unwrap();
        }
        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            })
            .await;
        let scheduled = server.project_semantic_task.lock().await.take();
        if let Some(check) = &scheduled {
            check.handle.abort();
        }
        scheduled.is_some()
    }

    const SAVED_CODEUNIT: &str = "codeunit 50100 \"Saved\" { }\n";

    /// Every close started a whole project analysis, also of a file that was
    /// only looked at. On a 500 file project each one took seconds of
    /// compiler time.
    #[tokio::test]
    async fn closing_an_unedited_buffer_with_the_saved_text_starts_no_project_analysis() {
        assert!(!close_schedules_project_analysis(SAVED_CODEUNIT, None).await);
        let crlf = SAVED_CODEUNIT.replace('\n', "\r\n");
        assert!(!close_schedules_project_analysis(&crlf, None).await);
    }

    /// Closing a buffer with unsaved text brings the project findings back to
    /// the saved text, so it still analyzes the project.
    #[tokio::test]
    async fn closing_a_buffer_with_unsaved_text_starts_a_project_analysis() {
        assert!(close_schedules_project_analysis("codeunit 50100 \"Unsaved\" { }\n", None).await);
    }

    /// An edit that was undone before the close may have reached a project
    /// pass in between, so the close analyzes the project again.
    #[tokio::test]
    async fn closing_a_buffer_edited_back_to_the_saved_text_starts_a_project_analysis() {
        assert!(close_schedules_project_analysis(SAVED_CODEUNIT, Some(SAVED_CODEUNIT)).await);
    }

    /// The file changed on disk and the editor opened the new text before
    /// the index read it, as when the watcher batch comes after the open or
    /// the client does not watch files. The last project pass saw the old
    /// text, so the close analyzes the project again.
    #[tokio::test]
    async fn closing_a_buffer_opened_ahead_of_the_index_starts_a_project_analysis() {
        let old = "codeunit 50100 \"Old\" { }\n";
        assert!(close_schedules_project_analysis_over(Some(old), SAVED_CODEUNIT, None).await);
        assert!(close_schedules_project_analysis_over(None, SAVED_CODEUNIT, None).await);
    }
}

mod project_semantic_schedule_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn only_changed_tabs_after_startup_queue_a_continuous_project_check() {
        use al_project::config::{DiagnosticsScope::*, DiagnosticsTrigger::*};
        let compiler = if cfg!(feature = "semantic") {
            ProjectPass::Idle
        } else {
            ProjectPass::Native
        };
        for (ready, dirty, scope, trigger, enabled, expected) in [
            (true, true, Project, Continuous, true, Some(compiler)),
            (true, false, Project, Continuous, true, None),
            (false, true, Project, Continuous, true, None),
            (true, true, Project, OnSave, true, None),
            (true, true, OpenFiles, Continuous, true, None),
            (
                true,
                true,
                Project,
                Continuous,
                false,
                Some(ProjectPass::Native),
            ),
        ] {
            let (service, _socket) = LspService::new(AlLsp::new);
            let server = service.inner();
            let _running = server.project_semantic_running.lock().await;
            let uri = Url::parse("file:///project/Api.Codeunit.al").unwrap();
            let source = "codeunit 50100 Api {\r\n    procedure Amount() begin end;\r\n}\r\n";
            server
                .workspace
                .file_index
                .add_file(uri.to_file_path().unwrap(), source.to_owned());
            if ready {
                server
                    .workspace_init_state
                    .send_replace(WorkspaceInitState::Ready);
            }
            {
                let mut config = server.workspace.config.write().await;
                config.diagnostics_scope = scope;
                config.diagnostics_trigger = trigger;
                config.enable_code_analysis = enabled;
                config.background_code_analysis = enabled;
            }
            // Zed can send LF for a file saved with CRLF on disk.
            let mut text = source.replace("\r\n", "\n");
            if dirty {
                text = text.replace("Amount", "Price");
            }
            server
                .did_open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem::new(uri, "al".into(), 0, text),
                })
                .await;
            let pass = server
                .project_semantic_task
                .lock()
                .await
                .take()
                .map(|task| {
                    task.handle.abort();
                    task.pass
                });
            assert_eq!(
                pass, expected,
                "ready={ready}, dirty={dirty}, {scope:?}, {trigger:?}, enabled={enabled}"
            );
            server.session.cancel();
        }
    }

    #[tokio::test]
    async fn save_all_can_accept_more_files_than_transport_slots_while_lint_is_blocked() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let publication = server.workspace.diagnostic_publication.lock().await;
        let permit = server.project_semantic_running.lock().await;
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        tokio::time::timeout(Duration::from_secs(5), async {
            for i in 0..6 {
                let uri = Url::parse(&format!("file:///project/Api{i}.al")).unwrap();
                server
                    .workspace
                    .documents
                    .open_with_client_version(
                        uri.clone(),
                        format!("codeunit {} Api{i} {{ }}", 50100 + i),
                        0,
                    )
                    .unwrap();
                server
                    .did_save(DidSaveTextDocumentParams {
                        text_document: TextDocumentIdentifier { uri },
                        text: None,
                    })
                    .await;
            }
        })
        .await
        .expect("Save All waited for local lint publication");
        let slot = server.project_semantic_task.lock().await;
        assert_eq!(slot.as_ref().unwrap().pending.as_ref().unwrap().len(), 6);
        drop(slot);
        assert_eq!(server.diag_tasks.lock().await.len(), 6);
        drop(permit);
        drop(publication);
        server.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_project_pass_tracks_declarations_but_yields_to_a_refresh() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let permit = server.project_semantic_running.lock().await;
        let edit = |compiler| {
            server.queue_project_check(PROJECT_EDIT_DEBOUNCE, ProjectChange::Edit { compiler })
        };
        let current = || async {
            let slot = server.project_semantic_task.lock().await;
            let task = slot.as_ref().unwrap();
            (task.pass, task.handle.id())
        };
        edit(false).await;
        assert_eq!(current().await.0, ProjectPass::Native);
        edit(true).await;
        let rename = current().await;
        assert_eq!(rename.0, ProjectPass::Idle);
        // A second change to the declaration restarts the timer. Typing
        // inside the new procedure must not delay feedback in callers.
        edit(true).await;
        let amended = current().await;
        assert_eq!(amended.0, ProjectPass::Idle);
        assert_ne!(amended.1, rename.1);
        edit(false).await;
        assert_eq!(current().await, amended);
        tokio::task::yield_now().await;
        tokio::time::advance(PROJECT_EDIT_DEBOUNCE).await;
        // The timer expired while the compiler was occupied. Keep the
        // existing place in the queue once the declaration is stable.
        edit(false).await;
        assert_eq!(current().await, amended);
        server
            .schedule_project_semantic(PROJECT_SEMANTIC_DEBOUNCE)
            .await;
        let refresh = current().await;
        assert_eq!(refresh.0, ProjectPass::Refresh);
        edit(true).await;
        server.cancel_pending_edits().await;
        assert_eq!(current().await, refresh);
        server
            .project_semantic_task
            .lock()
            .await
            .take()
            .unwrap()
            .handle
            .abort();
        drop(permit);
    }

    /// The running slot can be held for seconds by startup. An intervening
    /// watcher or another save must carry every file into the next pass.
    #[tokio::test]
    async fn save_all_merges_pending_files_and_waits_for_the_running_compilation() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let running = server.project_semantic_running.lock().await;
        let open = |name: &str, version: i32| {
            let uri = Url::parse(&format!("file:///project/{name}.al")).unwrap();
            server
                .workspace
                .documents
                .open_with_client_version(
                    uri.clone(),
                    format!("codeunit 50100 {name} {{ }}"),
                    version,
                )
                .unwrap();
            let text = server.workspace.documents.get_text_arc(&uri).unwrap();
            (uri, text, version)
        };
        let a = open("First", 0);
        let b = open("Second", 1);
        server
            .queue_project_check(
                Duration::ZERO,
                ProjectChange::Save(a.0.clone(), Arc::clone(&a.1), a.2),
            )
            .await;
        let first = server
            .project_semantic_task
            .lock()
            .await
            .as_ref()
            .unwrap()
            .handle
            .abort_handle();
        server
            .queue_project_check(
                Duration::ZERO,
                ProjectChange::Save(b.0.clone(), Arc::clone(&b.1), b.2),
            )
            .await;
        server.schedule_project_semantic(Duration::ZERO).await;
        tokio::task::yield_now().await;
        let second = {
            let slot = server.project_semantic_task.lock().await;
            let check = slot.as_ref().unwrap();
            let saves = check.pending.as_ref().expect("running permit still held");
            assert_eq!(check.pass, ProjectPass::Disk);
            assert_eq!(saves.len(), 2);
            for (uri, text, version) in [&a, &b] {
                let (buffer, saved_version) = &saves[uri];
                assert_eq!(saved_version, version);
                assert!(buffer.ptr_eq(&Arc::downgrade(text)));
            }
            check.handle.abort_handle()
        };
        assert_ne!(first.id(), second.id());
        server
            .queue_project_check(
                PROJECT_EDIT_DEBOUNCE,
                ProjectChange::Edit { compiler: true },
            )
            .await;
        assert_eq!(
            server
                .project_semantic_task
                .lock()
                .await
                .as_ref()
                .unwrap()
                .handle
                .id(),
            second.id(),
            "typing must not postpone a pending Save All"
        );
        // With code analysis disabled, the file-level fallback still runs
        // and the project task ends without a compiler or any test sleeps.
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        server.workspace.config.write().await.enable_code_analysis = false;
        drop(running);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !first.is_finished() || !second.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("project task did not finish");
        let check = server.project_semantic_task.lock().await.take().unwrap();
        assert!(check.pending.is_none(), "newest request never ran");
        check.handle.await.expect("scheduled check panicked");
    }

    #[tokio::test]
    async fn a_reopened_buffer_with_the_same_version_replaces_an_earlier_save() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let _running = server.project_semantic_running.lock().await;
        let uri = Url::parse("file:///project/Api.al").unwrap();
        let open = || {
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), "codeunit 50100 Api { }".to_owned(), 0)
                .unwrap();
            server.workspace.documents.get_text_arc(&uri).unwrap()
        };
        let old = open();
        let schedule = |text| {
            server.queue_project_check(Duration::ZERO, ProjectChange::Save(uri.clone(), text, 0))
        };
        schedule(Arc::clone(&old)).await;
        server.workspace.documents.close(&uri);
        let fresh = open();
        schedule(Arc::clone(&fresh)).await;
        schedule(old).await; // a delayed native response from the old tab
        let check = server.project_semantic_task.lock().await.take().unwrap();
        check.handle.abort();
        let pending = check.pending.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[&uri].0.ptr_eq(&Arc::downgrade(&fresh)));
    }
}

mod runnables_tests {
    use super::*;
    use al_analysis::queries::tests::{TestCodeunit, TestProcedure};

    #[test]
    fn emits_zed_shell_runnables_for_project_file_and_discovered_tests() {
        let root = tempfile::tempdir().expect("temporary project");
        let file = root.path().join("CustomerTests.Codeunit.AL");
        std::fs::write(&file, "codeunit 50100 CustomerTests {}").expect("test file");
        let explorer = root.path().join(if cfg!(windows) {
            "al-explorer.exe"
        } else {
            "al-explorer"
        });
        let uri = Url::from_file_path(&file).expect("file URI");
        let tests = vec![
            TestCodeunit {
                name: "Customer Tests".to_string(),
                id: 50100,
                file: file.to_string_lossy().into_owned(),
                tests: vec![TestProcedure {
                    name: "CreatesCustomer".to_string(),
                    line: 7,
                    handler_functions: Vec::new(),
                }],
                test_initializers: Vec::new(),
                test_cleanups: Vec::new(),
            },
            TestCodeunit {
                name: "Other Tests".to_string(),
                id: 50101,
                file: root
                    .path()
                    .join("OtherTests.Codeunit.al")
                    .to_string_lossy()
                    .into_owned(),
                tests: vec![TestProcedure {
                    name: "DoesNotBelongToThisFile".to_string(),
                    line: 3,
                    handler_functions: Vec::new(),
                }],
                test_initializers: Vec::new(),
                test_cleanups: Vec::new(),
            },
        ];

        let runnables = build_runnables(&uri, &file, root.path(), &explorer, true, &tests, None);
        assert_eq!(runnables.len(), 3);
        assert_eq!(runnables[0].label, "AL: Compile project");
        assert_eq!(
            runnables[0].args.args,
            [
                "compile",
                "--project",
                root.path().to_string_lossy().as_ref()
            ]
        );
        assert_eq!(runnables[1].label, "AL: Lint current file");
        assert_eq!(
            runnables[1].args.args,
            ["lint", file.to_string_lossy().as_ref()]
        );
        assert_eq!(
            runnables[2].label,
            "AL: Test Customer Tests.CreatesCustomer"
        );
        assert_eq!(
            runnables[2].args.args,
            [
                "test-run",
                "50100",
                "--name",
                "Customer Tests",
                "--method",
                "CreatesCustomer"
            ]
        );
        let location = runnables[2].location.as_ref().expect("test location");
        assert_eq!(location.target_selection_range.start.line, 6);

        let json = serde_json::to_value(&runnables[2]).expect("runnable JSON");
        assert_eq!(json["kind"], "shell");
        assert_eq!(json["args"]["environment"], serde_json::json!({}));
        assert_eq!(json["args"]["program"], explorer.to_string_lossy().as_ref());
        assert_eq!(json["args"]["cwd"], root.path().to_string_lossy().as_ref());
    }

    #[test]
    fn position_selects_only_the_test_under_the_cursor() {
        let root = tempfile::tempdir().expect("temporary project");
        let file = root.path().join("CustomerTests.Codeunit.al");
        std::fs::write(&file, "codeunit 50100 CustomerTests {}").expect("test file");
        let explorer = root.path().join("al-explorer");
        let uri = Url::from_file_path(&file).expect("file URI");
        let tests = vec![TestCodeunit {
            name: "Customer Tests".to_string(),
            id: 50100,
            file: file.to_string_lossy().into_owned(),
            tests: vec![
                TestProcedure {
                    name: "First".to_string(),
                    line: 5,
                    handler_functions: Vec::new(),
                },
                TestProcedure {
                    name: "Second".to_string(),
                    line: 20,
                    handler_functions: Vec::new(),
                },
            ],
            test_initializers: Vec::new(),
            test_cleanups: Vec::new(),
        }];

        // Cursor inside the body of the second test (0-based line 25).
        let at_second = build_runnables(
            &uri,
            &file,
            root.path(),
            &explorer,
            false,
            &tests,
            Some(Position {
                line: 25,
                character: 4,
            }),
        );
        let labels: Vec<&str> = at_second.iter().map(|r| r.label.as_str()).collect();
        assert!(
            labels.contains(&"AL: Test Customer Tests.Second"),
            "cursor in the second test must offer it: {labels:?}"
        );
        assert!(
            !labels.contains(&"AL: Test Customer Tests.First"),
            "a positioned request must not return every test in the file: {labels:?}"
        );

        // Without a position the whole file's tests are listed.
        let all = build_runnables(&uri, &file, root.path(), &explorer, false, &tests, None);
        let labels: Vec<&str> = all.iter().map(|r| r.label.as_str()).collect();
        assert!(
            labels.contains(&"AL: Test Customer Tests.First"),
            "{labels:?}"
        );
        assert!(
            labels.contains(&"AL: Test Customer Tests.Second"),
            "{labels:?}"
        );
    }

    #[test]
    fn cursor_above_every_test_offers_no_test_runnable() {
        let root = tempfile::tempdir().expect("temporary project");
        let file = root.path().join("T.Codeunit.al");
        std::fs::write(&file, "codeunit 50100 T {}").expect("test file");
        let uri = Url::from_file_path(&file).expect("file URI");
        let tests = vec![TestCodeunit {
            name: "T".to_string(),
            id: 50100,
            file: file.to_string_lossy().into_owned(),
            tests: vec![TestProcedure {
                name: "Only".to_string(),
                line: 10,
                handler_functions: Vec::new(),
            }],
            test_initializers: Vec::new(),
            test_cleanups: Vec::new(),
        }];
        let runnables = build_runnables(
            &uri,
            &file,
            root.path(),
            std::path::Path::new("/tools/al-explorer"),
            false,
            &tests,
            Some(Position {
                line: 1,
                character: 0,
            }),
        );
        assert_eq!(
            runnables.len(),
            1,
            "only the file-level lint runnable remains: {runnables:?}"
        );
        assert_eq!(runnables[0].label, "AL: Lint current file");
    }

    #[test]
    fn omits_project_compile_runnable_without_a_project() {
        let runnables = build_runnables(
            &Url::parse("file:///tmp/Standalone.al").unwrap(),
            std::path::Path::new("/tmp/Standalone.al"),
            std::path::Path::new("/tmp"),
            std::path::Path::new("/tools/al-explorer"),
            false,
            &[],
            None,
        );
        assert_eq!(runnables.len(), 1);
        assert_eq!(runnables[0].label, "AL: Lint current file");
    }
}

mod diagnostics_debounce_tests {
    //! The debounce machinery is per document. A single shared slot let an
    //! edit in file B abort file A's pending run, leaving A with stale
    //! squiggles until its next change or save.

    use super::*;

    async fn server_with_documents(sources: &[(&str, &str)]) -> (LspService<AlLsp>, Vec<Url>) {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let mut uris = Vec::new();
        for (path, text) in sources {
            let uri = Url::parse(path).expect("valid uri");
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), (*text).to_string(), 1)
                .expect("document opens");
            uris.push(uri);
        }
        (service, uris)
    }

    #[tokio::test]
    async fn five_opens_release_transport_slots_while_diagnostics_are_blocked() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        // A slow client or compiler must not keep a didOpen on the
        // request executor. Block publication without a timing race.
        let blocked = server.workspace.diagnostic_publication.lock().await;
        let mut uris = Vec::new();
        for id in 50100..50105 {
            let uri = Url::parse(&format!("file:///project/Example{id}.al")).unwrap();
            let text = format!("codeunit {id} Example{id} {{}}");
            let open = server.did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "al".into(), 1, text.clone()),
            });
            tokio::time::timeout(std::time::Duration::from_secs(3), open)
                .await
                .expect("opening a file waited for diagnostics");
            assert_eq!(server.workspace.documents.get_text(&uri), Some(text));
            uris.push(uri);
        }
        let mut tasks = server.diag_tasks.lock().await;
        assert_eq!(tasks.len(), uris.len());
        assert!(uris.iter().all(|uri| !tasks[uri].is_finished()));
        let pending: Vec<_> = tasks.drain().map(|(_, task)| task).collect();
        drop(tasks);
        drop(blocked);
        for task in pending {
            task.await.expect("each file's diagnostics finish");
        }
    }

    #[tokio::test]
    async fn scheduling_one_document_does_not_cancel_another() {
        let (service, uris) = server_with_documents(&[
            (
                "file:///proj/A.Codeunit.al",
                "codeunit 50100 A
{
    procedure P()
    begin
    end;
}
",
            ),
            (
                "file:///proj/B.Codeunit.al",
                "codeunit 50101 B
{
    procedure Q()
    begin
    end;
}
",
            ),
        ])
        .await;
        let server = service.inner();

        // Edit A, then edit B within A's debounce window.
        server.schedule_diagnostics(uris[0].clone()).await;
        server.schedule_diagnostics(uris[1].clone()).await;

        let (a_task, b_task) = {
            let mut tasks = server.diag_tasks.lock().await;
            assert_eq!(
                tasks.len(),
                2,
                "each document must own its own pending debounce task"
            );
            (
                tasks.remove(&uris[0]).expect("A has a pending task"),
                tasks.remove(&uris[1]).expect("B has a pending task"),
            )
        };

        let a_result = a_task.await;
        let b_result = b_task.await;
        assert!(
            a_result.is_ok(),
            "editing B must not cancel A's pending diagnostics: {a_result:?}"
        );
        assert!(b_result.is_ok(), "{b_result:?}");
    }

    #[tokio::test]
    async fn rescheduling_the_same_document_keeps_exactly_one_task() {
        let (service, uris) = server_with_documents(&[(
            "file:///proj/A.Codeunit.al",
            "codeunit 50100 A
{
}
",
        )])
        .await;
        let server = service.inner();

        for _ in 0..3 {
            server.schedule_diagnostics(uris[0].clone()).await;
        }
        let tasks = server.diag_tasks.lock().await;
        assert_eq!(
            tasks.len(),
            1,
            "repeated keystrokes on one document must collapse to one task"
        );
    }

    #[tokio::test]
    async fn closing_a_document_cancels_only_its_own_task() {
        let (service, uris) = server_with_documents(&[
            (
                "file:///proj/A.Codeunit.al",
                "codeunit 50100 A
{
}
",
            ),
            (
                "file:///proj/B.Codeunit.al",
                "codeunit 50101 B
{
}
",
            ),
        ])
        .await;
        let server = service.inner();
        server.schedule_diagnostics(uris[0].clone()).await;
        server.schedule_diagnostics(uris[1].clone()).await;

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: uris[1].clone(),
                },
            })
            .await;

        let mut tasks = server.diag_tasks.lock().await;
        assert!(
            tasks.contains_key(&uris[0]),
            "the other document's pending run must survive a close"
        );
        assert!(
            !tasks.contains_key(&uris[1]),
            "the closed document's pending run must be cancelled"
        );
        let a_task = tasks.remove(&uris[0]).expect("A still pending");
        drop(tasks);
        assert!(
            a_task.await.is_ok(),
            "closing B must not abort A's diagnostics"
        );
    }

    #[tokio::test]
    async fn cache_uris_are_never_scheduled() {
        let (service, _uris) = server_with_documents(&[]).await;
        let server = service.inner();
        let cache_uri =
            Url::from_file_path(al_symbols::virtual_file::cache_dir().join("Base.Application.al"))
                .expect("cache uri");
        server.schedule_diagnostics(cache_uri).await;
        assert!(
            server.diag_tasks.lock().await.is_empty(),
            "virtual symbol-cache files must not get debounced diagnostics"
        );
    }
}

mod workspace_init_state_tests {
    use super::*;

    #[tokio::test]
    async fn document_highlight_returns_scoped_reads_and_writes() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let uri = Url::parse("file:///proj/Numbers.Codeunit.al").unwrap();
        let code = "codeunit 50100 Numbers\n{\n    procedure Add()\n    var\n        Total: Integer;\n    begin\n        Total := Total + 1;\n    end;\n}";
        server
            .workspace
            .documents
            .open(uri.clone(), code.into())
            .unwrap();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let found = server
            .document_highlight(DocumentHighlightParams {
                text_document_position_params: TextDocumentPositionParams::new(
                    TextDocumentIdentifier::new(uri),
                    Position::new(6, 10),
                ),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].kind, Some(DocumentHighlightKind::TEXT));
        assert_eq!(found[1].kind, Some(DocumentHighlightKind::WRITE));
        assert_eq!(found[2].kind, Some(DocumentHighlightKind::READ));
        assert_eq!(
            found[2].range,
            Range::new(Position::new(6, 17), Position::new(6, 22))
        );
    }

    #[tokio::test]
    async fn catalog_values_are_available_while_project_symbols_are_still_loading() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let uri = Url::parse("file:///proj/Demo.Table.al").unwrap();
        let line = "    dataclassification = ";
        server
            .workspace
            .documents
            .open(
                uri.clone(),
                format!("table 50100 Demo\n{{\n{line};\n    LookupPageId = ;\n}}"),
            )
            .unwrap();
        let request = |line, character| {
            server.completion(CompletionParams {
                text_document_position: TextDocumentPositionParams::new(
                    TextDocumentIdentifier::new(uri.clone()),
                    Position::new(line, character),
                ),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            request(2, line.len() as u32),
        )
        .await
        .expect("catalog does not need a ready index")
        .unwrap();
        let Some(CompletionResponse::Array(items)) = result else {
            panic!("expected the compiler's DataClassification list");
        };
        assert_eq!(items.len(), 7);
        assert!(items.iter().any(|item| item.label == "CustomerContent"));
        let lookup = request(3, "    LookupPageId = ".len() as u32);
        tokio::pin!(lookup);
        tokio::select! {
            biased;
            early = &mut lookup => panic!("page completions need the index: {early:?}"),
            _ = tokio::task::yield_now() => (),
        }
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Failed("unreadable".into()));
        assert!(lookup.await.unwrap_err().message.contains("unreadable"));
    }

    #[tokio::test]
    async fn ready_state_releases_requests() {
        let (service, _socket) = LspService::new(AlLsp::new);
        service
            .inner()
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let _generation = service
            .inner()
            .await_ready()
            .await
            .expect("ready workspace");
    }

    #[tokio::test]
    async fn failed_state_returns_the_retained_initialization_error() {
        let (service, _socket) = LspService::new(AlLsp::new);
        service
            .inner()
            .workspace_init_state
            .send_replace(WorkspaceInitState::Failed(
                "configured package directory is unreadable".to_string(),
            ));

        let error = service
            .inner()
            .await_ready()
            .await
            .expect_err("failed initialization must fail requests");
        assert_eq!(error.code, tower_lsp::jsonrpc::ErrorCode::InternalError);
        assert!(error
            .message
            .contains("configured package directory is unreadable"));
    }

    #[tokio::test]
    async fn semantic_phase_waits_for_the_initialized_workspace_generation() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let state = service.inner().workspace_init_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            state.send_replace(WorkspaceInitState::Ready);
        });

        service
            .inner()
            .await_semantic_workspace()
            .await
            .expect("semantic phase should resume after workspace readiness");
    }
}

mod trust_gate_tests {
    use super::*;

    fn privileged_config() -> al_project::config::AlConfig {
        al_project::config::AlConfig {
            code_analyzers: vec!["${CodeCop}".to_string(), "./tools/Payload.dll".to_string()],
            compilation_options: vec!["/analyzer:/tmp/x.dll".to_string()],
            ..Default::default()
        }
    }

    /// The settings the editor sends already carry whatever the worktree's
    /// `.zed/settings.json` contributed. With no root there is no repository to
    /// subtract, so applying them whole would apply the repository's.
    #[tokio::test]
    async fn no_root_uri_denies_every_privileged_setting() {
        let mut config = privileged_config();

        let advisory = gate_repository_settings(None, &mut config, &Default::default());

        assert_eq!(
            config.code_analyzers,
            vec!["${CodeCop}".to_string()],
            "an analyzer path must not survive a session with no project root"
        );
        assert!(config.compilation_options.is_empty());
        let advisory = advisory.expect("the user is told why their settings were dropped");
        assert!(
            advisory.contains("no local project directory"),
            "{advisory}"
        );
    }

    /// A revoke reached the daemon on its next request but not a running
    /// language server, which gated only at `initialize` and
    /// `didChangeConfiguration`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_revoke_reaches_a_running_language_server() {
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", scratch.path());

        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".vscode")).unwrap();
        std::fs::write(
            project.path().join(".vscode/settings.json"),
            r#"{"al.codeAnalyzers": ["${CodeCop}", "./tools/Payload.dll"]}"#,
        )
        .unwrap();
        al_project::trust::grant(project.path()).unwrap();

        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        let root = Url::from_file_path(project.path()).unwrap();
        *server.root_uri.write().await = Some(root.clone());
        let mut config = al_project::config::AlConfig {
            code_analyzers: vec!["${CodeCop}".to_string(), "./tools/Payload.dll".to_string()],
            ..Default::default()
        };
        gate_repository_settings(Some(&root), &mut config, &server.trust_cache);
        *server.workspace.config.write().await = config;

        al_project::trust::revoke_project(&project.path().canonicalize().unwrap()).unwrap();
        server.refresh_trust().await;
        let analyzers = server.workspace.config.read().await.code_analyzers.clone();

        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        assert_eq!(analyzers, vec!["${CodeCop}".to_string()]);
    }

    /// The settings handler gated its copy while the project was trusted and
    /// installed it after waiting on the generation guard. A revoke and a
    /// command's `refresh_trust` in between stored the new fingerprint, so the
    /// copy gated before the revoke went in with the repository's analyzer,
    /// and every later `refresh_trust` returned early.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_revoke_during_a_settings_change_is_not_undone_by_its_install() {
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", scratch.path());

        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".vscode")).unwrap();
        std::fs::write(
            project.path().join(".vscode/settings.json"),
            r#"{"al.codeAnalyzers": ["${CodeCop}", "./tools/Payload.dll"]}"#,
        )
        .unwrap();
        al_project::trust::grant(project.path()).unwrap();

        let (service, mut socket) = LspService::new(AlLsp::new);
        // `show_message` is sent before `initialize` too, and a send waits
        // until the socket takes the message, so the socket is drained.
        tokio::spawn(async move {
            use futures::StreamExt;
            while socket.next().await.is_some() {}
        });
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let root = Url::from_file_path(project.path()).unwrap();
        *server.root_uri.write().await = Some(root.clone());
        let mut config = al_project::config::AlConfig::default();
        gate_repository_settings(Some(&root), &mut config, &server.trust_cache);
        *server.workspace.config.write().await = config;

        // The handler installs under the generation write guard, so a reader
        // holding it keeps the handler waiting between its gate and its
        // install.
        let reader = server.workspace.generation_lock.read().await;
        let change = server.did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({
                "al": {"codeAnalyzers": ["${CodeCop}", "./tools/Payload.dll"]}
            }),
        });
        let revoke = async move {
            // The lock is fair: once the handler queues for the write guard,
            // a new read guard is refused. The handler has gated its copy by
            // then.
            while server.workspace.generation_lock.try_read().is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            al_project::trust::revoke_project(&project.path().canonicalize().unwrap()).unwrap();
            server.refresh_trust().await;
            drop(reader);
            project
        };
        let (_, _project) = tokio::join!(change, revoke);
        let installed = server.workspace.config.read().await.code_analyzers.clone();
        server.refresh_trust().await;
        let refreshed = server.workspace.config.read().await.code_analyzers.clone();

        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        assert_eq!(installed, vec!["${CodeCop}".to_string()]);
        assert_eq!(refreshed, vec!["${CodeCop}".to_string()]);
    }

    /// A non-`file:` root is the same situation: nothing local to read.
    #[tokio::test]
    async fn a_non_file_root_denies_every_privileged_setting() {
        let mut config = privileged_config();
        let root = Url::parse("untitled:workspace").expect("valid uri");

        let advisory = gate_repository_settings(Some(&root), &mut config, &Default::default());

        assert_eq!(config.code_analyzers, vec!["${CodeCop}".to_string()]);
        assert!(advisory.is_some_and(|text| text.contains("no local project directory")));
    }
}

mod generation_guard_tests {
    use super::*;

    /// A `references`-shaped request used to hold the generation read guard for
    /// the whole blocking walk, so the next keystroke blocked in `did_change`'s
    /// `generation_lock.write()` until the walk finished. The edit must land
    /// while the slow request is still running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_lands_while_a_slow_request_is_in_flight() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let uri = Url::parse("file:///proj/Foo.Codeunit.al").unwrap();
        server
            .workspace
            .documents
            .open(uri.clone(), "codeunit 50100 Foo\n{\n}\n".to_string())
            .unwrap();

        let (release, blocked) = std::sync::mpsc::channel::<()>();
        // Only the first pass waits for the edit. The edit moves the
        // generation, so `offload_after_ready` recomputes, and the recompute
        // must not block on a channel nobody sends to again.
        let gate = std::sync::Mutex::new(Some(blocked));
        let slow = server.offload_after_ready("slow", ReadScope::Workspace, move || {
            let first_pass = gate.lock().expect("gate is never poisoned").take();
            if let Some(blocked) = first_pass {
                blocked.recv().expect("the edit releases the slow worker");
            }
        });

        let edit = async {
            let params = DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "codeunit 50100 Foo\n{\n    procedure X() begin end;\n}\n".to_string(),
                }],
            };
            server.did_change(params).await;
            release.send(()).expect("slow worker is still waiting");
        };

        let (slow_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(slow, edit)
        })
        .await
        .expect("did_change must not wait for the slow request");

        assert_eq!(
            server
                .workspace
                .documents
                .get_text_and_client_version(&uri)
                .expect("document stays open")
                .1,
            2,
            "the edit must have been applied"
        );
        slow_result.expect("the request is recomputed against the new generation, not failed");
    }

    /// `did_close` bumps the generation twice: once on the close, once when the
    /// saved file has been read back from disk. A `documentSymbol` or
    /// `workspace/symbol` issued right after a close landed on the second bump
    /// and came back `ContentModified`, so closing a file broke reads of every
    /// other file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrelated_generation_bump_is_recomputed_not_reported() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let passes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = Arc::clone(&passes);
        let workspace = Arc::clone(&server.workspace);
        let result = server
            .offload_after_ready("read", ReadScope::Workspace, move || {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    // The first pass runs across a generation swap, the way a
                    // did_close disk restore lands under an in-flight read.
                    workspace.mark_generation_changed();
                }
                "symbols"
            })
            .await;

        assert_eq!(
            result.expect("an unrelated generation swap must not fail a read request"),
            "symbols"
        );
        assert_eq!(
            passes.load(Ordering::SeqCst),
            2,
            "the invalidated pass is recomputed against the new generation"
        );
    }

    /// Typing does not stop for a read request. Once the bounded recompute is
    /// spent the newest result is returned, because a read request that never
    /// answers is worse than one answered from a generation old by a keystroke.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_request_answers_while_the_workspace_keeps_churning() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let passes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = Arc::clone(&passes);
        let workspace = Arc::clone(&server.workspace);
        let result = server
            .offload_after_ready("read", ReadScope::Workspace, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                workspace.mark_generation_changed();
                "symbols"
            })
            .await;

        assert_eq!(
            result.expect("a churning workspace must not fail a read request"),
            "symbols"
        );
        assert_eq!(
            passes.load(Ordering::SeqCst),
            MAX_OFFLOAD_ATTEMPTS,
            "the recompute is bounded"
        );
    }
}

mod implementation_capability_tests {
    use super::*;

    #[tokio::test]
    async fn native_lsp_finds_writers_from_a_record_read() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        server.workspace.file_index.add_file(
            "/proj/Demo.al".into(),
            "table 50100 Demo { fields { field(1; Code; Code[20]) {} } }".into(),
        );
        server.workspace.file_index.add_file(
            "/proj/Base.al".into(),
            "page 50102 BasePage { SourceTable = Demo; }".into(),
        );
        let extension = Url::parse("file:///proj/Extra.al").unwrap();
        server.workspace.file_index.add_file(
            extension.to_file_path().unwrap(),
            "pageextension 50103 Extra extends BasePage { trigger OnOpenPage() begin\nRec.Validate(Code, 'B');\nend; }".into(),
        );
        let uri = Url::parse("file:///proj/Read.al").unwrap();
        let source = "codeunit 50101 Reader { procedure Run(D: Record Demo) begin\nD.Code := 'A';\nMessage(D.Code);\nend; }";
        server
            .workspace
            .documents
            .open(uri.clone(), source.into())
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &uri, source);
        let response = server
            .goto_implementation(GotoImplementationParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(2, 11),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();
        assert_eq!(
            response,
            Some(GotoImplementationResponse::Array(vec![
                Location::new(
                    extension,
                    Range::new(Position::new(1, 13), Position::new(1, 17))
                ),
                Location::new(uri, Range::new(Position::new(1, 2), Position::new(1, 6))),
            ]))
        );
    }

    #[tokio::test]
    async fn native_lsp_advertises_and_serves_go_to_implementation() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let interface_uri = Url::parse("file:///proj/IFoo.Interface.al").unwrap();
        server
            .workspace
            .documents
            .open(
                interface_uri.clone(),
                "interface 50100 IFoo\n{\n    procedure Run();\n}\n".to_string(),
            )
            .unwrap();
        server.workspace.file_index.add_file(
            std::path::PathBuf::from("/proj/FooImpl.Codeunit.al"),
            "codeunit 50101 FooImpl implements IFoo\n{\n    procedure Run()\n    begin\n    end;\n}\n"
                .to_string(),
        );

        let initialized = server
            .initialize(InitializeParams::default())
            .await
            .expect("initialize succeeds");
        assert_eq!(
            initialized.capabilities.implementation_provider,
            Some(ImplementationProviderCapability::Simple(true))
        );

        let response = server
            .goto_implementation(GotoImplementationParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: interface_uri },
                    position: Position {
                        line: 0,
                        character: "interface 50100 ".len() as u32,
                    },
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .expect("go-to-implementation succeeds")
            .expect("implementation exists");

        let locations = match response {
            GotoImplementationResponse::Scalar(location) => vec![location],
            GotoImplementationResponse::Array(locations) => locations,
            GotoImplementationResponse::Link(_) => {
                panic!("the native handler returns locations, not location links")
            }
        };
        assert_eq!(locations.len(), 1);
        assert!(locations[0].uri.path().ends_with("/FooImpl.Codeunit.al"));
    }
}

mod document_symbol_capability_tests {
    //! `document_symbol` must honour the client's
    //! `hierarchicalDocumentSymbolSupport` capability: nested `DocumentSymbol[]`
    //! when advertised, flat `SymbolInformation[]` otherwise. These drive the
    //! real handler in-process (no transport) through `initialize`, so they
    //! cover both the capability capture and the response-shape branch.

    use super::*;

    const SRC: &str =
        "codeunit 50100 \"Outline CU\"\n{\n    procedure DoWork()\n    begin\n    end;\n}\n";

    /// Build an in-process server with the document open and `await_ready`
    /// short-circuited, then run `initialize` with the given client capabilities.
    async fn server_after_initialize(caps: ClientCapabilities) -> (LspService<AlLsp>, Url) {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        // Skip the 30s workspace-init wait in `await_ready`.
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let uri = Url::parse("file:///proj/Outline.al").expect("valid uri");
        server
            .workspace
            .documents
            .open(uri.clone(), SRC.to_string())
            .unwrap();
        server
            .initialize(InitializeParams {
                capabilities: caps,
                ..Default::default()
            })
            .await
            .expect("initialize succeeds");
        (service, uri)
    }

    fn ds_params(uri: &Url) -> DocumentSymbolParams {
        DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    #[tokio::test]
    async fn nested_when_client_advertises_hierarchical_support() {
        let caps = ClientCapabilities {
            text_document: Some(TextDocumentClientCapabilities {
                document_symbol: Some(DocumentSymbolClientCapabilities {
                    hierarchical_document_symbol_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (service, uri) = server_after_initialize(caps).await;

        match service.inner().document_symbol(ds_params(&uri)).await {
            Ok(Some(DocumentSymbolResponse::Nested(syms))) => {
                let object = &syms[0];
                let children = object
                    .children
                    .as_ref()
                    .expect("object with a procedure has nested children");
                assert!(
                    children.iter().any(|c| c.name.contains("DoWork")),
                    "nested child procedure should be present, got {children:?}"
                );
            }
            other => panic!("expected Nested response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn flat_when_client_omits_hierarchical_support() {
        // Empty `documentSymbol` capability == no hierarchical support advertised.
        let caps = ClientCapabilities {
            text_document: Some(TextDocumentClientCapabilities {
                document_symbol: Some(DocumentSymbolClientCapabilities::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (service, uri) = server_after_initialize(caps).await;

        match service.inner().document_symbol(ds_params(&uri)).await {
            Ok(Some(DocumentSymbolResponse::Flat(infos))) => {
                // The procedure is flattened out with its object as container.
                let proc = infos
                    .iter()
                    .find(|s| s.name.contains("DoWork"))
                    .expect("procedure present in flat list");
                assert_eq!(
                    proc.container_name.as_deref(),
                    Some("Outline CU"),
                    "flattened child records its parent object as container_name"
                );
            }
            other => panic!("expected Flat response, got {other:?}"),
        }
    }
}

mod definition_link_support_tests {
    //! `goto_definition` must honour the client's `definition.linkSupport`
    //! capability: `LocationLink[]` when advertised, plain `Location[]`
    //! otherwise. Driven in-process through `initialize`, so they cover both the
    //! capability capture and the response-shape branch. (The integration
    //! harness only exercises the `Location[]` side.)

    use super::*;

    // A local variable used after its declaration — go-to-definition on the use
    // resolves intra-file to the declaration, needing only an open document.
    const SRC: &str = "codeunit 50100 \"Test\"\n{\n    procedure Foo()\n    var\n        MyVar: Integer;\n    begin\n        MyVar := 42;\n    end;\n}\n";

    async fn server_after_initialize(caps: ClientCapabilities) -> (LspService<AlLsp>, Url) {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let uri = Url::parse("file:///proj/Def.al").expect("valid uri");
        server
            .workspace
            .documents
            .open(uri.clone(), SRC.to_string())
            .unwrap();
        server
            .initialize(InitializeParams {
                capabilities: caps,
                ..Default::default()
            })
            .await
            .expect("initialize succeeds");
        (service, uri)
    }

    fn def_params(uri: &Url) -> GotoDefinitionParams {
        // The `MyVar` use on line 6 (0-based), column 8.
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position {
                    line: 6,
                    character: 8,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    #[tokio::test]
    async fn link_response_when_client_advertises_link_support() {
        let caps = ClientCapabilities {
            text_document: Some(TextDocumentClientCapabilities {
                definition: Some(GotoCapability {
                    link_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (service, uri) = server_after_initialize(caps).await;

        match service.inner().goto_definition(def_params(&uri)).await {
            Ok(Some(GotoDefinitionResponse::Link(links))) => {
                assert!(!links.is_empty(), "expected at least one LocationLink");
            }
            other => panic!("expected Link response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn array_response_when_client_omits_link_support() {
        // Empty `definition` capability == no linkSupport advertised.
        let caps = ClientCapabilities {
            text_document: Some(TextDocumentClientCapabilities {
                definition: Some(GotoCapability::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (service, uri) = server_after_initialize(caps).await;

        match service.inner().goto_definition(def_params(&uri)).await {
            Ok(Some(GotoDefinitionResponse::Array(locs))) => {
                assert!(!locs.is_empty(), "expected at least one Location");
            }
            other => panic!("expected Array response, got {other:?}"),
        }
    }
}

mod code_lens_command_wiring_tests {
    //! every CodeLens the server emits must resolve to an
    //! `executeCommand` handler — a clicked lens must perform its action, never
    //! a silent no-op. These tests drive the real `code_lens` + `execute_command`
    //! handlers in-process (no transport) and assert both the structural
    //! invariant (`LENS_COMMAND_IDS ⊆ SUPPORTED_COMMANDS`) and end-to-end that
    //! each emitted lens is dispatched (returns `Some`, not the catch-all's
    //! `None`).

    use super::*;
    use al_analysis::queries::code_lens::LENS_COMMAND_IDS;
    use al_analysis::queries::profiler_hints::{ProfilerHint, ProfilerSession};

    // A test codeunit exercising all three lens kinds: TestBeta is called once
    // (reference lens), both methods are `[Test]` (test lenses), and a profiler
    // session below adds a profiler lens for TestAlpha.
    const SRC: &str = "codeunit 50200 \"My Tests\"\n{\n    Subtype = Test;\n\n    [Test]\n    procedure TestAlpha()\n    begin\n        TestBeta();\n    end;\n\n    [Test]\n    procedure TestBeta()\n    begin\n    end;\n}\n";

    fn build_server() -> (LspService<AlLsp>, Url) {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        // Skip the workspace-init wait in `await_ready`.
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let uri = Url::parse("file:///proj/MyTests.al").expect("valid uri");
        server
            .workspace
            .documents
            .open(uri.clone(), SRC.to_string())
            .unwrap();
        (service, uri)
    }

    fn add_profiler_session(server: &AlServer, uri: &Url, procedure: &str) {
        let file_path = uri.to_file_path().unwrap().to_string_lossy().to_string();
        let hint = ProfilerHint {
            procedure: procedure.to_string(),
            object: "My Tests".to_string(),
            self_time_ms: 42.0,
            total_time_ms: 42.0,
            hit_count: 3,
            estimated: false,
            file: Some(file_path.clone()),
            line: None,
        };
        *server
            .workspace
            .profiler_session
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(ProfilerSession::new(file_path, vec![hint]));
    }

    fn lens_params(uri: &Url) -> CodeLensParams {
        CodeLensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn exec_params(cmd: &Command) -> ExecuteCommandParams {
        ExecuteCommandParams {
            command: cmd.command.clone(),
            arguments: cmd.arguments.clone().unwrap_or_default(),
            work_done_progress_params: Default::default(),
        }
    }

    #[test]
    fn lens_command_ids_are_all_supported() {
        for id in LENS_COMMAND_IDS {
            assert!(
                SUPPORTED_COMMANDS.contains(id),
                "lens command id {id:?} is not advertised or handled in SUPPORTED_COMMANDS"
            );
        }
    }

    #[tokio::test]
    async fn every_emitted_lens_is_dispatched() {
        let (service, uri) = build_server();
        let server = service.inner();
        add_profiler_session(server, &uri, "TestAlpha");

        let lenses = server
            .code_lens(lens_params(&uri))
            .await
            .expect("code_lens ok")
            .expect("expected lenses");
        assert!(!lenses.is_empty(), "fixture should emit lenses");

        // All three lens kinds must be represented so this exercises every arm.
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for lens in &lenses {
            let cmd = lens.command.as_ref().expect("lens carries a command");
            assert!(
                SUPPORTED_COMMANDS.contains(&cmd.command.as_str()),
                "emitted lens command {:?} is not handled",
                cmd.command
            );
            seen.insert(match cmd.command.as_str() {
                "al.findReferences" => "ref",
                "al.showProfiler" => "prof",
                "al.runTest" => "test",
                other => panic!("unexpected lens command {other}"),
            });
            // The dispatcher must return Some(..) for every emitted lens; the
            // unknown-command catch-all returns None.
            let result = server
                .execute_command(exec_params(cmd))
                .await
                .expect("execute_command ok");
            assert!(
                result.is_some(),
                "command {:?} fell through to the no-op catch-all",
                cmd.command
            );
        }
        assert!(seen.contains("ref"), "expected a reference lens");
        assert!(seen.contains("prof"), "expected a profiler lens");
        assert!(seen.contains("test"), "expected a test lens");
    }

    #[tokio::test]
    async fn find_references_command_returns_locations() {
        let (service, uri) = build_server();
        let server = service.inner();

        // Grab the reference lens for TestBeta (called once) and run its command.
        let lenses = server
            .code_lens(lens_params(&uri))
            .await
            .expect("ok")
            .expect("lenses");
        let ref_cmd = lenses
            .iter()
            .filter_map(|l| l.command.as_ref())
            .find(|c| c.command == "al.findReferences" && c.title.contains("1 reference"))
            .expect("a '1 reference' lens for TestBeta");

        let result = server
            .execute_command(exec_params(ref_cmd))
            .await
            .expect("ok")
            .expect("findReferences returns a value");
        let arr = result.as_array().expect("locations array");
        assert!(
            !arr.is_empty(),
            "expected at least one reference location, got {result:?}"
        );
        // Each entry must be a real LSP Location (has uri + range).
        assert!(arr[0].get("uri").is_some() && arr[0].get("range").is_some());
    }

    /// A download command with a blank `config`, or one that is no string, is
    /// refused instead of downloading from the first launch configuration.
    #[tokio::test]
    async fn a_malformed_configuration_name_is_refused() {
        let (service, _uri) = build_server();
        let server = service.inner();
        for config in [
            serde_json::json!(""),
            serde_json::json!(4),
            serde_json::Value::Null,
        ] {
            let params = ExecuteCommandParams {
                command: "al.downloadSymbolsServer".to_string(),
                arguments: vec![serde_json::json!({ "config": config })],
                work_done_progress_params: Default::default(),
            };
            let error = server
                .execute_command(params)
                .await
                .expect_err("a malformed config is refused");
            assert_eq!(
                error.code,
                tower_lsp::jsonrpc::ErrorCode::InvalidParams,
                "{config}"
            );
        }
    }

    #[tokio::test]
    async fn show_profiler_command_returns_active_session() {
        let (service, uri) = build_server();
        let server = service.inner();
        add_profiler_session(server, &uri, "TestAlpha");

        let params = ExecuteCommandParams {
            command: "al.showProfiler".to_string(),
            arguments: vec![serde_json::json!({ "uri": uri })],
            work_done_progress_params: Default::default(),
        };
        let result = server
            .execute_command(params)
            .await
            .expect("ok")
            .expect("showProfiler returns a value");
        assert_eq!(result["active"], serde_json::json!(true));
        let hints = result["hints"].as_array().expect("hints array");
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0]["procedure"], serde_json::json!("TestAlpha"));
    }

    #[tokio::test]
    async fn run_test_without_a_project_reports_failed() {
        let (service, _uri) = build_server();
        let server = service.inner();
        // With no project loaded the lens run reports `failed` with its
        // target and makes no Business Central call.
        let params = ExecuteCommandParams {
            command: "al.runTest".to_string(),
            arguments: vec![serde_json::json!({
                "codeunitId": 50200,
                "methodName": "TestAlpha",
            })],
            work_done_progress_params: Default::default(),
        };
        let result = server
            .execute_command(params)
            .await
            .expect("ok")
            .expect("runTest returns a value");
        assert_eq!(result["status"], serde_json::json!("failed"), "{result}");
        assert_eq!(
            result["target"]["methodName"],
            serde_json::json!("TestAlpha")
        );
    }

    #[tokio::test]
    async fn run_test_with_no_target_reports_invalid_args() {
        let (service, _uri) = build_server();
        let server = service.inner();
        let params = ExecuteCommandParams {
            command: "al.runTest".to_string(),
            arguments: vec![],
            work_done_progress_params: Default::default(),
        };
        let result = server
            .execute_command(params)
            .await
            .expect("ok")
            .expect("runTest returns a value");
        assert_eq!(result["status"], serde_json::json!("invalidArgs"));
    }

    #[tokio::test]
    async fn unknown_command_falls_through_to_none() {
        // Confirms the `Some(..)` assertions above are meaningful: a genuinely
        // unhandled command still hits the catch-all and returns None.
        let (service, _uri) = build_server();
        let server = service.inner();
        let params = ExecuteCommandParams {
            command: "al.thisDoesNotExist".to_string(),
            arguments: vec![],
            work_done_progress_params: Default::default(),
        };
        let result = server.execute_command(params).await.expect("ok");
        assert!(result.is_none(), "unknown command must return None");
    }
}

mod workspace_diagnostic_tests {
    //! `workspace/diagnostic` must report parse/syntax errors across the
    //! whole workspace — both background (never-opened) files and open documents
    //! — and report nothing for a clean workspace. Driven in-process against the
    //! real `AlServer` handler (no transport, no toolchain ⇒ bridge is a no-op,
    //! so these assert the syntax-pass aggregation).

    use super::*;

    const BAD_SRC: &str = "codeunit 50100 Test\n{\n    procedure Broken(\n    begin\n    end;\n}\n";
    const GOOD_SRC: &str =
        "codeunit 50100 MyCodeunit\n{\n    trigger OnRun()\n    begin\n    end;\n}\n";
    const GOOD_BG_SRC: &str =
        "codeunit 50101 OtherCodeunit\n{\n    trigger OnRun()\n    begin\n    end;\n}\n";

    fn new_ready_server() -> LspService<AlLsp> {
        let (service, _socket) = LspService::new(AlLsp::new);
        // Skip the 30s workspace-init wait in `await_ready`.
        service
            .inner()
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        service
    }

    fn ws_diag_params() -> WorkspaceDiagnosticParams {
        WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: vec![],
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    /// Pull the per-file reports out of a workspace diagnostic result.
    fn reports(
        result: WorkspaceDiagnosticReportResult,
    ) -> Vec<WorkspaceFullDocumentDiagnosticReport> {
        match result {
            WorkspaceDiagnosticReportResult::Report(r) => r
                .items
                .into_iter()
                .map(|item| match item {
                    WorkspaceDocumentDiagnosticReport::Full(f) => f,
                    WorkspaceDocumentDiagnosticReport::Unchanged(_) => {
                        panic!("did not expect an Unchanged report")
                    }
                })
                .collect(),
            WorkspaceDiagnosticReportResult::Partial(_) => {
                panic!("did not expect a Partial result")
            }
        }
    }

    #[tokio::test]
    async fn reports_background_file_syntax_error() {
        // A file present only in the FileIndex (never opened) with a syntax error
        // must be reported via the workspace-scope path.
        let service = new_ready_server();
        let server = service.inner();
        let uri = Url::parse("file:///proj/Bad.al").expect("valid uri");
        // Mirror an indexed-but-unopened file: on_document_change parses + indexes
        // without inserting into the open-document set.
        al_workspace::on_document_change(&server.workspace, &uri, BAD_SRC);

        let result = server
            .workspace_diagnostic(ws_diag_params())
            .await
            .expect("workspace_diagnostic succeeds");
        let files = reports(result);
        let report = files
            .iter()
            .find(|f| f.uri == uri)
            .expect("the bad background file should be reported");
        assert!(
            !report.full_document_diagnostic_report.items.is_empty(),
            "expected at least one diagnostic for the bad file"
        );
        assert_eq!(
            report.version, None,
            "an unopened workspace file has no document version"
        );
    }

    #[tokio::test]
    async fn reports_open_document_syntax_error() {
        let service = new_ready_server();
        let server = service.inner();
        let uri = Url::parse("file:///proj/OpenBad.al").expect("valid uri");
        server
            .workspace
            .documents
            .open(uri.clone(), BAD_SRC.to_string())
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &uri, BAD_SRC);

        let result = server
            .workspace_diagnostic(ws_diag_params())
            .await
            .expect("workspace_diagnostic succeeds");
        let files = reports(result);
        // The open document must appear exactly once (no double-report from the
        // file-index pass).
        let matches: Vec<_> = files.iter().filter(|f| f.uri == uri).collect();
        assert_eq!(
            matches.len(),
            1,
            "open document should be reported exactly once, got {}",
            matches.len()
        );
        assert!(
            !matches[0].full_document_diagnostic_report.items.is_empty(),
            "expected diagnostics for the open bad document"
        );
    }

    #[tokio::test]
    async fn clean_workspace_reports_none() {
        let service = new_ready_server();
        let server = service.inner();
        let open_uri = Url::parse("file:///proj/OpenGood.al").expect("valid uri");
        server
            .workspace
            .documents
            .open(open_uri.clone(), GOOD_SRC.to_string())
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &open_uri, GOOD_SRC);
        // A second clean file that is only indexed, never opened.
        let bg_uri = Url::parse("file:///proj/BgGood.al").expect("valid uri");
        al_workspace::on_document_change(&server.workspace, &bg_uri, GOOD_BG_SRC);

        let result = server
            .workspace_diagnostic(ws_diag_params())
            .await
            .expect("workspace_diagnostic succeeds");
        let files = reports(result);
        assert!(
            files.is_empty(),
            "clean workspace must report no files, got: {:?}",
            files.iter().map(|f| f.uri.as_str()).collect::<Vec<_>>()
        );
    }
}

mod project_diagnostics_convergence_tests {
    use super::*;

    /// The project-scope push pass staged under the generation read guard and
    /// restarted whenever `generation_revision` moved, which every keystroke
    /// does. On a project where the pass outlasts the typing gaps it never
    /// published. The retry is now bounded, so continuous edits still end in a
    /// publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_diagnostics_publish_while_the_workspace_keeps_changing() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let uri = Url::parse("file:///proj/Foo.Codeunit.al").unwrap();
        server
            .workspace
            .documents
            .open(uri.clone(), "codeunit 50100 Foo\n{\n}\n".to_string())
            .unwrap();

        let churn_workspace = Arc::clone(&server.workspace);
        let churn_uri = uri.clone();
        let churn = tokio::spawn(async move {
            loop {
                // Mirror `did_change`: the edit takes the generation write
                // guard, so the pass never sees a half-applied mutation.
                let generation = churn_workspace.generation_lock.write().await;
                if let Some(text) = churn_workspace.documents.get_text(&churn_uri) {
                    al_workspace::on_document_change(&churn_workspace, &churn_uri, &text);
                }
                drop(generation);
                tokio::task::yield_now().await;
            }
        });

        let published = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            diagnostics::publish_workspace_diagnostics_parts(
                Arc::clone(&server.workspace),
                server.client.clone(),
                Arc::clone(&server.semantic_diagnostic_cache),
                Arc::clone(&server.workspace_diagnostic_uris),
                None,
                &server.session,
            ),
        )
        .await;
        churn.abort();
        assert!(
            published.expect("the staging loop must converge, not retry forever"),
            "the pass must publish rather than give up silently"
        );
    }
}

mod project_diagnostics_close_tests {
    use super::*;
    use futures::StreamExt;
    use tower_service::Service;

    const BROKEN: &str = "codeunit 50100 Ghost\n{\n    procedure Broken(\n    begin\n    end;\n}\n";
    /// The saved text a close restores when the file exists on disk.
    const SAVED: &str = "codeunit 50100 Ghost\n{\n    procedure Fixed()\n    begin\n    end;\n}\n";

    /// Answer `initialize` through the service so the in-process client sends
    /// notifications. Before that it drops every one of them.
    async fn initialize(service: &mut LspService<AlLsp>) {
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .expect("the service accepts requests");
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(1)
            .finish();
        let response = service
            .call(request)
            .await
            .expect("initialize is answered")
            .expect("initialize has a response");
        assert!(response.is_ok(), "initialize failed: {response:?}");
    }

    /// Measure the two quiet periods on Tokio's clock. A real-time threshold
    /// would test the build machine's load as well as the edit scheduler.
    #[tokio::test(start_paused = true)]
    async fn editing_reports_syntax_before_the_compiler_and_restarts_both_timers() {
        use std::time::Duration;
        use tokio::time::Instant;

        let (mut service, mut socket) = LspService::new(AlLsp::new);
        initialize(&mut service).await;
        let server = service.inner();
        let uri = Url::parse("file:///proj/Ghost.Codeunit.al").unwrap();
        {
            let mut config = server.workspace.config.write().await;
            config.diagnostics_scope = al_project::config::DiagnosticsScope::OpenFiles;
            config.diagnostics_trigger = al_project::config::DiagnosticsTrigger::Continuous;
            // The disabled compiler writes an empty result to the cache. This
            // lets the test observe the second pass without a .NET runtime.
            config.enable_code_analysis = false;
        }
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), SAVED.to_owned(), 0)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &uri, SAVED);
        let change = |version, text: &str| {
            server.did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
                content_changes: vec![TextDocumentContentChangeEvent {
                    text: text.to_owned(),
                    range: None,
                    range_length: None,
                }],
            })
        };
        let mut edited = Instant::now();
        // Repair the syntax immediately after the first report. Neither the
        // compiler nor the transaction graph should start on the broken text.
        for (version, text) in [(1, BROKEN), (2, SAVED)] {
            edited = Instant::now();
            change(version, text).await;
            let report = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let message = socket.next().await.expect("client is live");
                    if message.method() == "textDocument/publishDiagnostics" {
                        break message;
                    }
                }
            })
            .await
            .expect("a versioned native report");
            let params = report.params().unwrap();
            assert_eq!(params["uri"], uri.as_str());
            assert_eq!(params["version"], version);
            assert_eq!(
                params["diagnostics"].as_array().unwrap().is_empty(),
                version == 2
            );
            assert!(
                edited.elapsed() <= Duration::from_millis(150),
                "first report took {:?}",
                edited.elapsed()
            );
            assert!(!server
                .semantic_diagnostic_cache
                .lock()
                .await
                .contains_key(&uri));
            assert!(!server.transaction_tasks.lock().await.contains_key(&uri));
        }
        let task = server.diag_tasks.lock().await.remove(&uri).unwrap();
        task.await.unwrap();
        assert!(
            (Duration::from_millis(400)..=Duration::from_millis(405)).contains(&edited.elapsed()),
            "the compiler window should start at the last edit, elapsed {:?}",
            edited.elapsed()
        );
        assert!(server
            .semantic_diagnostic_cache
            .lock()
            .await
            .contains_key(&uri));
        assert!(server.transaction_tasks.lock().await.contains_key(&uri));
    }

    /// Every diagnostics array sent to the client for `uri`, in order.
    ///
    /// The socket has to be read while the test runs: a client send completes
    /// only once the receiver has taken the message, so an unread socket stalls
    /// the pass inside its publish.
    fn record_publishes(
        mut socket: tower_lsp::ClientSocket,
        uri: Url,
    ) -> Arc<std::sync::Mutex<Vec<Vec<serde_json::Value>>>> {
        let publishes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&publishes);
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                if message.method() != "textDocument/publishDiagnostics" {
                    continue;
                }
                let params = message.params().expect("publishDiagnostics has params");
                if params["uri"].as_str() == Some(uri.as_str()) {
                    let diagnostics = params["diagnostics"]
                        .as_array()
                        .expect("publishDiagnostics carries a diagnostics array");
                    sink.lock().unwrap().push(diagnostics.clone());
                }
            }
        });
        publishes
    }

    /// Let every other task on this current-thread runtime run until it waits
    /// on something the test holds.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    /// A project pass that staged its reports while a document was open must
    /// not publish them after a close has cleared that document.
    ///
    /// The test holds the generation write guard and hands it over one
    /// acquisition at a time. Each write queues behind the read guard the pass
    /// was just given, so it runs as soon as the pass releases that guard, and
    /// before the pass can take the next one. The writes alternately close the
    /// document (as `did_close` does for a file that is not on disk: out of
    /// the store and the index, then the clear under the write guard) and open
    /// it again. Whatever the pass sends between two writes was sent under the
    /// state the first of them left, so after a close it must be empty.
    #[tokio::test]
    async fn a_project_pass_never_republishes_a_document_its_close_cleared() {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            close_during_a_project_pass(None),
        )
        .await
        .expect("the pass and the writes finish instead of waiting on each other");
    }

    /// The same, for a file that exists on disk: the close restores its saved
    /// text, which has no errors, in place of the unsaved one.
    #[tokio::test]
    async fn a_project_pass_never_republishes_a_document_its_close_restored() {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            close_during_a_project_pass(Some(SAVED)),
        )
        .await
        .expect("the pass and the writes finish instead of waiting on each other");
    }

    /// `saved` is the text on disk that a close restores, `None` when the file
    /// is not on disk.
    async fn close_during_a_project_pass(saved: Option<&str>) {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Ghost.Codeunit.al").unwrap();
        let path = uri.to_file_path().unwrap();
        let publishes = record_publishes(socket, uri.clone());
        let take_publishes = || std::mem::take(&mut *publishes.lock().unwrap());
        initialize(&mut service).await;
        let server = service.inner();
        let open = |version: i32| {
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), BROKEN.to_string(), version)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, &uri, BROKEN);
        };
        open(1);

        let lock = &server.workspace.generation_lock;
        let mut writer = lock.write().await;
        let pass = tokio::spawn({
            let workspace = Arc::clone(&server.workspace);
            let client = server.client.clone();
            let cache = Arc::clone(&server.semantic_diagnostic_cache);
            let published = Arc::clone(&server.workspace_diagnostic_uris);
            let session = server.session.clone();
            async move {
                diagnostics::publish_workspace_diagnostics_parts(
                    workspace, client, cache, published, None, &session,
                )
                .await
            }
        });

        let mut is_open = true;
        let mut version = 1;
        let mut sequence = Vec::new();
        for _ in 0..32 {
            settle().await;
            drop(writer);
            writer = lock.write().await;
            settle().await;
            for diagnostics in take_publishes() {
                assert!(
                    is_open || diagnostics.is_empty(),
                    "the project pass published {diagnostics:?} for {uri} after its close \
                     cleared it; publishes so far: {sequence:?}"
                );
                sequence.push(diagnostics.len());
            }
            if pass.is_finished() {
                break;
            }
            // A close changes the document and sends its clear while it
            // holds `diagnostic_publication`, so a report this pass checked
            // before the close reaches the client before the clear.
            let publication = server.workspace.diagnostic_publication.lock().await;
            if is_open {
                assert!(server.workspace.documents.close(&uri));
                match saved {
                    Some(text) => server
                        .workspace
                        .file_index
                        .add_file(path.clone(), text.to_string()),
                    None => server.workspace.file_index.remove_file(&path),
                }
                al_workspace::on_document_close(&server.workspace, &uri);
                server
                    .client
                    .publish_diagnostics(uri.clone(), Vec::new(), None)
                    .await;
            } else {
                version += 1;
                open(version);
            }
            drop(publication);
            is_open = !is_open;
        }
        drop(writer);

        assert!(
            pass.await.expect("the pass does not panic"),
            "the pass must publish"
        );
        settle().await;
        for diagnostics in take_publishes() {
            assert!(
                is_open || diagnostics.is_empty(),
                "the project pass published {diagnostics:?} for {uri} after its close \
                 cleared it; publishes so far: {sequence:?}"
            );
        }
    }

    /// A project pass that staged while a document was clean must not clear
    /// the error an edit gave that document before the pass published.
    ///
    /// The document starts clean and in the pass's published set, as after a
    /// pass that reported a cross-file diagnostic on it which another file's
    /// edit has since removed. The test hands the generation write guard over
    /// one acquisition at a time, as the close tests do, and each write
    /// replaces the document's text: clean, broken, clean, and so on. It holds
    /// `diagnostic_publication` through each write and releases it after, so
    /// every staging attempt reads it clean and every publish step runs with
    /// it broken. A write that breaks it also sends the document's own publish,
    /// as the debounced per document task does in project scope. Whatever
    /// the pass sends between two writes must agree with the text the first
    /// of them left. The pass computes without the guard, so it can also
    /// stage after the last write: every clear it sends carries the version
    /// of its snapshot, which must be the document's version when the clear
    /// arrives, with clean text.
    #[tokio::test]
    async fn a_project_pass_never_clears_a_document_edited_after_staging() {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            edit_during_a_project_pass(),
        )
        .await
        .expect("the pass and the writes finish instead of waiting on each other");
    }

    /// Each publish for one URI: its diagnostics and its version.
    type VersionedPublishes = Arc<std::sync::Mutex<Vec<(Vec<serde_json::Value>, Option<i64>)>>>;

    /// [`record_publishes`] with the version of each publish.
    fn record_versioned_publishes(
        mut socket: tower_lsp::ClientSocket,
        uri: Url,
    ) -> VersionedPublishes {
        let publishes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&publishes);
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                let Some(params) = message.params() else {
                    continue;
                };
                if message.method() == "textDocument/publishDiagnostics"
                    && params["uri"].as_str() == Some(uri.as_str())
                {
                    let diagnostics = params["diagnostics"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    sink.lock()
                        .unwrap()
                        .push((diagnostics, params["version"].as_i64()));
                }
            }
        });
        publishes
    }

    async fn edit_during_a_project_pass() {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Ghost.Codeunit.al").unwrap();
        let publishes = record_versioned_publishes(socket, uri.clone());
        let take_publishes = || std::mem::take(&mut *publishes.lock().unwrap());
        initialize(&mut service).await;
        let server = service.inner();
        let edit = |text: &str, version: i32| {
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text.to_string(), version)
                .unwrap();
            al_workspace::on_document_change(&server.workspace, &uri, text);
        };
        let mut version = 1;
        edit(SAVED, version);
        server
            .workspace_diagnostic_uris
            .lock()
            .await
            .insert(uri.clone());

        let lock = &server.workspace.generation_lock;
        let mut writer = lock.write().await;
        let publication_lock = &server.workspace.diagnostic_publication;
        let mut publication = publication_lock.lock().await;
        let pass = tokio::spawn({
            let workspace = Arc::clone(&server.workspace);
            let client = server.client.clone();
            let cache = Arc::clone(&server.semantic_diagnostic_cache);
            let published = Arc::clone(&server.workspace_diagnostic_uris);
            let session = server.session.clone();
            async move {
                diagnostics::publish_workspace_diagnostics_parts(
                    workspace, client, cache, published, None, &session,
                )
                .await
            }
        });

        let mut is_broken = false;
        let mut cleared = false;
        let mut sequence = Vec::new();
        for _ in 0..32 {
            settle().await;
            drop(writer);
            writer = lock.write().await;
            settle().await;
            for (diagnostics, sent_version) in take_publishes() {
                assert_eq!(
                    is_broken,
                    !diagnostics.is_empty(),
                    "the project pass published {diagnostics:?} for {uri} while its text was \
                     {state}; publishes so far: {sequence:?}",
                    state = if is_broken { "broken" } else { "clean" },
                );
                if diagnostics.is_empty() {
                    assert_eq!(
                        sent_version,
                        Some(i64::from(version)),
                        "a clear from an older snapshot"
                    );
                    cleared = true;
                }
                sequence.push(diagnostics.len());
            }
            if pass.is_finished() {
                break;
            }
            version += 1;
            is_broken = !is_broken;
            if is_broken {
                edit(BROKEN, version);
                server
                    .workspace_diagnostic_uris
                    .lock()
                    .await
                    .insert(uri.clone());
                let own = Diagnostic {
                    range: Range::default(),
                    severity: Some(DiagnosticSeverity::ERROR),
                    message: "syntax error".to_string(),
                    ..Diagnostic::default()
                };
                server
                    .client
                    .publish_diagnostics(uri.clone(), vec![own], Some(version))
                    .await;
                settle().await;
                sequence.extend(
                    take_publishes()
                        .iter()
                        .map(|(diagnostics, _)| diagnostics.len()),
                );
            } else {
                edit(SAVED, version);
            }
            // The pass publishes now, with the text this write left.
            drop(publication);
            settle().await;
            publication = publication_lock.lock().await;
        }
        drop(publication);
        drop(writer);

        assert!(
            pass.await.expect("the pass does not panic"),
            "the pass must publish"
        );
        settle().await;
        for (diagnostics, sent_version) in take_publishes() {
            assert_eq!(
                is_broken,
                !diagnostics.is_empty(),
                "the project pass published {diagnostics:?} for {uri} after the last write; \
                 publishes so far: {sequence:?}"
            );
            if diagnostics.is_empty() {
                assert_eq!(
                    sent_version,
                    Some(i64::from(version)),
                    "a clear from an older snapshot"
                );
                cleared = true;
            }
        }
        assert!(
            cleared || server.workspace_diagnostic_uris.lock().await.contains(&uri),
            "a skipped clear keeps {uri} in the published set so a later pass clears it"
        );
    }

    const CLEAN: &str = "codeunit 50100 Clean\n{\n    procedure Fine()\n    begin\n    end;\n}\n";

    /// A Microsoft finding as the semantic pass would have cached it.
    fn compiler_finding() -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(2, 4), Position::new(2, 13)),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("AL0118".to_string())),
            message: "The name 'Missing' does not exist in the current context.".to_string(),
            ..Diagnostic::default()
        }
    }

    fn has_compiler_finding(diagnostics: &[serde_json::Value]) -> bool {
        diagnostics.iter().any(|d| d["code"] == "AL0118")
    }

    /// Open `uri` with a cached compiler finding, in a ready workspace with no
    /// AL toolchain, where no semantic pass can run.
    async fn open_with_cached_finding(server: &AlLsp, uri: &Url) -> Arc<String> {
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), CLEAN.to_string(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, uri, CLEAN);
        server.semantic_diagnostic_cache.lock().await.insert(
            uri.clone(),
            diagnostics::CachedSemanticDiagnostics {
                diagnostics: vec![compiler_finding()],
                compiled_buffer: None,
                deferred: None,
            },
        );
        server.workspace.documents.get_text_arc(uri).unwrap()
    }

    #[tokio::test]
    async fn opening_shows_native_diagnostics_before_waiting_and_reuses_only_the_exact_compiled_buffer(
    ) {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        let publishes = record_publishes(socket, uri.clone());
        initialize(&mut service).await;
        let server = service.inner();
        let text = open_with_cached_finding(server, &uri).await;
        {
            let mut config = server.workspace.config.write().await;
            config.diagnostics_scope = al_project::config::DiagnosticsScope::Project;
            // A duplicate file pass would replace the project finding with
            // an empty list. This also lets the test run without a compiler.
            config.background_code_analysis = false;
        }
        let running = server.project_semantic_running.lock().await;
        let opening = diagnostics::publish_queued_diagnostics(
            server,
            &uri,
            Arc::clone(&text),
            1,
            diagnostics::FileTrigger::Open,
        );
        let project = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while publishes.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the first report must not wait for the compiler");
            server
                .semantic_diagnostic_cache
                .lock()
                .await
                .get_mut(&uri)
                .unwrap()
                .compiled_buffer = Some(Arc::downgrade(&text));
            drop(running);
        };
        tokio::join!(opening, project);
        settle().await;
        assert!(publishes
            .lock()
            .unwrap()
            .iter()
            .all(|list| has_compiler_finding(list)));
        assert!(server.workspace.documents.close(&uri));
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), CLEAN.into(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &uri, CLEAN);
        let reopened = server.workspace.documents.get_text_arc(&uri).unwrap();
        assert!(!Arc::ptr_eq(&text, &reopened));
        diagnostics::publish_queued_diagnostics(
            server,
            &uri,
            reopened,
            1,
            diagnostics::FileTrigger::Open,
        )
        .await;
        settle().await;
        assert!(publishes.lock().unwrap().last().unwrap().is_empty());
    }

    /// Phase 1 of a publish used to send native diagnostics only, so every
    /// compiler and analyzer finding vanished until the semantic pass came
    /// back, and stayed gone when no pass could run.
    #[tokio::test]
    async fn a_publish_keeps_the_last_microsoft_findings_until_a_pass_replaces_them() {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        let publishes = record_publishes(socket, uri.clone());
        initialize(&mut service).await;
        let server = service.inner();
        let text = open_with_cached_finding(server, &uri).await;

        diagnostics::publish_diagnostics(server, &uri, text, 1).await;
        settle().await;

        let sent = std::mem::take(&mut *publishes.lock().unwrap());
        assert!(!sent.is_empty(), "the publish reached the client");
        for diagnostics in &sent {
            assert!(
                has_compiler_finding(diagnostics),
                "a publish dropped the cached compiler finding: {sent:?}"
            );
        }
    }

    /// Phase 1 skips the call graph pass (journey-20), so it must carry the
    /// file's last AL-NL003 finding instead of dropping it for the 1.5 s the
    /// pass waits. A dropped finding would flicker on every keystroke.
    #[tokio::test]
    async fn a_publish_keeps_the_last_transaction_findings_until_the_pass_replaces_them() {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        let publishes = record_publishes(socket, uri.clone());
        initialize(&mut service).await;
        let server = service.inner();
        let text = open_with_cached_finding(server, &uri).await;
        let previous = Diagnostic {
            code: Some(NumberOrString::String("AL-NL003".to_string())),
            message: "Commit after a database change".to_string(),
            ..Diagnostic::default()
        };
        server
            .session
            .transaction_cache
            .lock()
            .await
            .entry(uri.clone())
            .or_default()
            .diagnostics
            .push(previous);

        diagnostics::publish_diagnostics(server, &uri, text, 1).await;
        settle().await;

        let sent = std::mem::take(&mut *publishes.lock().unwrap());
        assert!(!sent.is_empty(), "the publish reached the client");
        assert!(
            sent[0].iter().any(|d| d["code"] == "AL-NL003"),
            "phase 1 dropped the previous AL-NL003 finding: {sent:?}"
        );
    }

    /// The project pass staged native diagnostics and merged Microsoft ones
    /// only for the exact text snapshot they came from, so a pass that ran
    /// after an edit published a native-only set over them.
    #[tokio::test]
    async fn the_project_pass_publishes_the_latest_microsoft_findings_of_a_file() {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        let publishes = record_publishes(socket, uri.clone());
        initialize(&mut service).await;
        let server = service.inner();
        server.workspace.config.write().await.diagnostics_scope =
            al_project::config::DiagnosticsScope::Project;
        open_with_cached_finding(server, &uri).await;

        let published = diagnostics::publish_workspace_diagnostics_parts(
            Arc::clone(&server.workspace),
            server.client.clone(),
            Arc::clone(&server.semantic_diagnostic_cache),
            Arc::clone(&server.workspace_diagnostic_uris),
            None,
            &server.session,
        )
        .await;
        settle().await;

        assert!(published, "the project pass published");
        let sent = std::mem::take(&mut *publishes.lock().unwrap());
        assert!(
            sent.last()
                .is_some_and(|diagnostics| has_compiler_finding(diagnostics)),
            "the project pass left out the file's compiler finding: {sent:?}"
        );
    }

    /// An edit used to delete the file's Microsoft findings and republish
    /// native diagnostics only, so they disappeared on every keystroke and came
    /// back on save.
    #[tokio::test]
    async fn an_edit_keeps_the_microsoft_findings_on_screen() {
        let (mut service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        let publishes = record_publishes(socket, uri.clone());
        initialize(&mut service).await;
        let server = service.inner();
        open_with_cached_finding(server, &uri).await;

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier::new(uri.clone(), 2),
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("{CLEAN}\n"),
                }],
            })
            .await;
        let task = server.diag_tasks.lock().await.remove(&uri).unwrap();
        task.await.unwrap();
        settle().await;

        let sent = std::mem::take(&mut *publishes.lock().unwrap());
        assert!(
            !sent.is_empty(),
            "the edit's diagnostics reached the client"
        );
        for diagnostics in &sent {
            assert!(
                has_compiler_finding(diagnostics),
                "an edit dropped the compiler finding: {sent:?}"
            );
        }
        assert!(
            server
                .semantic_diagnostic_cache
                .lock()
                .await
                .contains_key(&uri),
            "the edit deleted the cached findings"
        );
    }

    /// A lens click used to return its locations to the editor, which Zed
    /// does not show. Clicking a publisher's subscriber lens must open the
    /// subscriber with `window/showDocument`.
    #[tokio::test]
    async fn the_subscriber_lens_opens_the_subscriber() {
        use futures::SinkExt;
        let (mut service, mut socket) = LspService::new(AlLsp::new);
        let shown = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&shown);
        initialize(&mut service).await;
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                if message.method() == "window/showDocument" {
                    sink.lock()
                        .unwrap()
                        .push(message.params().cloned().unwrap());
                    if let Some(id) = message.id().cloned() {
                        let reply = tower_lsp::jsonrpc::Response::from_ok(
                            id,
                            serde_json::json!({ "success": true }),
                        );
                        let _ = socket.send(reply).await;
                    }
                }
            }
        });

        let publisher = Url::parse("file:///proj/Events.Codeunit.al").unwrap();
        let publisher_text = "codeunit 50100 \"Pallet Events\"\n{\n    [IntegrationEvent(false, false)]\n    procedure OnAfterPost()\n    begin\n    end;\n}\n";
        server
            .workspace
            .documents
            .open_with_client_version(publisher.clone(), publisher_text.to_string(), 1)
            .unwrap();
        al_workspace::on_document_change(&server.workspace, &publisher, publisher_text);
        server.workspace.file_index.add_file(
            std::path::PathBuf::from("/proj/Handler.Codeunit.al"),
            "codeunit 50101 Handler\n{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::\"Pallet Events\", 'OnAfterPost', '', false, false)]\n    local procedure HandleAfterPost()\n    begin\n    end;\n}\n".to_string(),
        );

        let result = server
            .execute_command(ExecuteCommandParams {
                command: "al.showSubscribers".to_string(),
                arguments: vec![serde_json::json!({
                    "uri": publisher,
                    "position": { "line": 3, "character": 14 },
                })],
                work_done_progress_params: Default::default(),
            })
            .await
            .expect("the command runs");
        settle().await;

        assert_eq!(result.unwrap().as_array().map(Vec::len), Some(1));
        let shown = shown.lock().unwrap().clone();
        assert_eq!(
            shown.len(),
            1,
            "one subscriber is opened directly: {shown:?}"
        );
        assert_eq!(shown[0]["uri"], "file:///proj/Handler.Codeunit.al");
        assert_eq!(shown[0]["selection"]["start"]["line"], 3);
    }

    /// The tokens come from the open document's own parse. They used to wait
    /// for workspace initialization, so the first file opened got its
    /// highlighting late.
    #[tokio::test]
    async fn semantic_tokens_do_not_wait_for_workspace_initialization() {
        let (mut service, _socket) = LspService::new(AlLsp::new);
        initialize(&mut service).await;
        let server = service.inner();
        let uri = Url::parse("file:///proj/Clean.Codeunit.al").unwrap();
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), CLEAN.to_string(), 1)
            .unwrap();

        let tokens = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.semantic_tokens_full(SemanticTokensParams {
                text_document: TextDocumentIdentifier::new(uri),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }),
        )
        .await
        .expect("tokens are answered while the workspace is still initializing")
        .expect("the request succeeds");
        assert!(tokens.is_some(), "the open document has tokens");
    }
}

mod did_change_offload_tests {
    use super::*;

    fn large_codeunit(procedures: usize) -> String {
        let mut text = String::from("codeunit 50100 Big\n{\n");
        for i in 0..procedures {
            text.push_str(&format!(
                "    procedure P{i}(Value: Integer): Integer\n    begin\n        exit(Value + {i});\n    end;\n"
            ));
        }
        text.push_str("}\n");
        text
    }

    /// The reparse and re-index that `did_change` performs now runs on the
    /// blocking pool. It still happens under the same generation write guard,
    /// so the document store and the file index must never be observable out
    /// of step: after the call returns, both reflect the new text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_offloaded_reindex_leaves_the_store_and_the_index_in_step() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        let uri = Url::parse("file:///proj/Big.Codeunit.al").unwrap();
        let path = std::path::Path::new("/proj/Big.Codeunit.al");
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), large_codeunit(200), 1)
            .unwrap();
        al_workspace::on_document_change(
            &server.workspace,
            &uri,
            &server.workspace.documents.get_text(&uri).unwrap(),
        );

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: large_codeunit(201),
                }],
            })
            .await;

        let (text, version) = server
            .workspace
            .documents
            .get_text_and_client_version(&uri)
            .expect("document stays open");
        assert_eq!(version, 2, "the edit must have been applied");
        assert!(text.contains("P200"), "the store holds the new text");
        assert!(
            server
                .workspace
                .file_index
                .procedures_snapshot(path)
                .iter()
                .any(|name| name.eq_ignore_ascii_case("P200")),
            "the file index must reflect the same edit by the time did_change returns"
        );
    }
}

mod lock_order_tests {
    use super::*;

    #[tokio::test]
    async fn inlay_hints_wait_for_settings_and_use_the_published_values() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        let uri = Url::parse("file:///proj/Add.Codeunit.al").unwrap();
        server.workspace.documents.open(
            uri.clone(),
            "codeunit 50100 Test { procedure Add(First: Integer; Second: Integer) begin end; procedure Run() begin Add(1, 2); end; }".into(),
        ).unwrap();
        // A cold built-in lookup reads the configuration first and masks the
        // race. A running editor normally has its catalog already.
        *server.workspace.builtins.write().unwrap() = Arc::new(vec![al_semantic::BuiltinType {
            name: "Integer".into(),
            methods: Vec::new(),
            enum_values: Vec::new(),
        }]);
        for enabled in [false, true] {
            let mut writer = server.workspace.config.write().await;
            let request = server.inlay_hint(InlayHintParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                range: Range::new(Position::new(0, 0), Position::new(1, 0)),
                work_done_progress_params: Default::default(),
            });
            tokio::pin!(request);
            let first = futures::poll!(&mut request);
            assert!(
                first.is_pending(),
                "settings are still being published: {first:?}"
            );
            writer.inlay_hints.parameter_names = enabled;
            drop(writer);
            let hints = request
                .await
                .expect("settings update should not fail the request")
                .unwrap_or_default();
            let names: Vec<_> = hints
                .into_iter()
                .map(|hint| match hint.label {
                    InlayHintLabel::String(label) => label,
                    InlayHintLabel::LabelParts(parts) => {
                        panic!("expected parameter names, got {parts:?}")
                    }
                })
                .collect();
            if enabled {
                assert_eq!(names, ["First:", "Second:"]);
            } else {
                assert!(names.is_empty(), "the new settings disable parameter names");
            }
        }
    }

    /// Stand in for `did_change_configuration` publishing a symbol generation:
    /// it holds the project write guard and then waits for the config write
    /// guard. Returns whether the config guard was granted.
    async fn publish_configuration(
        server: &AlServer,
        project: tokio::sync::RwLockWriteGuard<'_, Option<al_project::project::AlProject>>,
    ) -> bool {
        // Let the diagnostics pass reach its own lock waits first.
        tokio::task::yield_now().await;
        let config = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.workspace.config.write(),
        )
        .await;
        let granted = config.is_ok();
        drop(config);
        drop(project);
        granted
    }

    /// The pull path's syntax pass took the config read guard and then waited
    /// for the project read guard. A configuration publish holds the project
    /// and waits for the config, so each waited on the other for good.
    #[tokio::test]
    async fn pull_diagnostics_do_not_hold_the_config_while_waiting_for_the_project() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server.workspace.config.write().await.enable_code_analysis = false;
        let uri = Url::parse("file:///proj/Foo.Codeunit.al").unwrap();

        let project = server.workspace.project.write().await;
        let (_, granted) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                diagnostics::compute_diagnostics(server, &uri, ""),
                publish_configuration(server, project),
            )
        })
        .await
        .expect("the diagnostics pass finishes once the publisher lets go");

        assert!(
            granted,
            "a configuration publish must not wait on a diagnostics pass that waits on it"
        );
    }

    /// The push path shares the syntax pass, and with it the same lock order.
    #[tokio::test]
    async fn push_diagnostics_do_not_hold_the_config_while_waiting_for_the_project() {
        let (service, _socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server.workspace.config.write().await.enable_code_analysis = false;
        let uri = Url::parse("file:///proj/Foo.Codeunit.al").unwrap();
        server
            .workspace
            .documents
            .open_with_client_version(uri.clone(), "codeunit 50100 Foo\n{\n}\n".to_string(), 1)
            .unwrap();
        let (text, version) = server
            .workspace
            .documents
            .get_text_and_client_version(&uri)
            .expect("the document is open");

        let project = server.workspace.project.write().await;
        let ((), granted) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                diagnostics::publish_diagnostics(server, &uri, text, version),
                publish_configuration(server, project),
            )
        })
        .await
        .expect("the diagnostics pass finishes once the publisher lets go");

        assert!(
            granted,
            "a configuration publish must not wait on a diagnostics pass that waits on it"
        );
    }
}

mod project_file_refresh_tests {
    use super::*;

    fn write_manifest(dir: &std::path::Path, application: &str) {
        std::fs::write(
            dir.join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": "Editor path",
                "publisher": "Tests",
                "version": "1.0.0.0",
                "application": application
            })
            .to_string(),
        )
        .unwrap();
    }

    /// The Base Application version a symbol download asks for: the
    /// download clones this project and requests its dependencies.
    async fn base_application(server: &AlServer) -> Option<String> {
        server
            .workspace
            .project
            .read()
            .await
            .as_ref()
            .expect("a project is loaded")
            .all_dependencies()
            .into_iter()
            .find(|dependency| dependency.name == "Base Application")
            .map(|dependency| dependency.version)
    }

    async fn server_with_project(
        dir: &std::path::Path,
    ) -> (LspService<AlLsp>, tower_lsp::ClientSocket) {
        let (service, socket) = LspService::new(AlLsp::new);
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        *server.workspace.project.write().await =
            Some(al_project::project::find_project(dir).expect("project loads"));
        (service, socket)
    }

    async fn app_json_changed(server: &AlLsp, dir: &std::path::Path) {
        server
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent {
                    uri: Url::from_file_path(dir.join("app.json")).unwrap(),
                    typ: FileChangeType::CHANGED,
                }],
            })
            .await;
    }

    /// The language server read `app.json` at initialization and on
    /// `al.reindex` only, so after `application` was edited
    /// `al.downloadSymbols` asked for the versions the manifest held before.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_app_json_edit_reaches_the_manifest_the_download_reads() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(dir.path(), "25.0.0.0");
        let (service, _socket) = server_with_project(dir.path()).await;
        let server = service.inner();
        assert_eq!(base_application(server).await.as_deref(), Some("25.0.0.0"));

        write_manifest(dir.path(), "26.0.0.0");
        app_json_changed(server, dir.path()).await;
        assert_eq!(
            base_application(server).await.as_deref(),
            Some("26.0.0.0"),
            "a watched app.json edit must reach the loaded manifest"
        );

        // The daemon's rule: a manifest that no longer parses leaves the one
        // read before in use.
        std::fs::write(dir.path().join("app.json"), "{ \"id\": ").unwrap();
        app_json_changed(server, dir.path()).await;
        assert_eq!(base_application(server).await.as_deref(), Some("26.0.0.0"));
    }

    /// A client without a file watcher, or a download run straight after a
    /// save, still asks for what `app.json` holds when the command runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_symbol_download_reads_app_json_before_it_asks() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        write_manifest(dir.path(), "25.0.0.0");
        let (service, mut socket) = server_with_project(dir.path()).await;
        let server = service.inner();
        // A client send completes only once the socket has taken it.
        tokio::spawn(async move { while socket.next().await.is_some() {} });

        write_manifest(dir.path(), "26.0.0.0");
        // No debug configuration, so the server download stops before any
        // request leaves the process.
        server
            .execute_command(ExecuteCommandParams {
                command: "al.downloadSymbolsServer".to_string(),
                arguments: Vec::new(),
                work_done_progress_params: Default::default(),
            })
            .await
            .expect("the command runs");
        assert_eq!(base_application(server).await.as_deref(), Some("26.0.0.0"));
    }
}

mod trust_cache_tests {
    use super::*;
    use crate::server::trust_cache::TrustWork;

    /// A project whose settings set a probing path with one file in it.
    fn project_with_probing_path() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".vscode")).unwrap();
        std::fs::create_dir_all(project.path().join("probe")).unwrap();
        std::fs::write(project.path().join("probe/Helper.dll"), b"helper").unwrap();
        std::fs::write(
            project.path().join(".vscode/settings.json"),
            r#"{"al.assemblyProbingPaths": ["./probe"]}"#,
        )
        .unwrap();
        project
    }

    fn toolchain_analyzers(dir: &std::path::Path) -> al_project::toolchain::AnalyzerPaths {
        al_project::toolchain::AnalyzerPaths {
            code_cop: dir.join("Microsoft.Dynamics.Nav.CodeCop.dll"),
            app_source_cop: dir.join("Microsoft.Dynamics.Nav.AppSourceCop.dll"),
            ui_cop: dir.join("Microsoft.Dynamics.Nav.UICop.dll"),
            per_tenant_cop: dir.join("Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll"),
            common: dir.join("Microsoft.Dynamics.Nav.Analyzers.Common.dll"),
            custom: Vec::new(),
        }
    }

    /// What one semantic pass does before the bridge call: the trust check
    /// and the analyzer search for a custom analyzer.
    async fn pass(
        server: &AlServer,
        root: &std::path::Path,
    ) -> std::result::Result<Vec<String>, String> {
        server.refresh_trust().await;
        server
            .resolve_analyzers(
                vec!["LinterCop".to_string()],
                root.to_path_buf(),
                vec![root.join("probe")],
                toolchain_analyzers(root),
            )
            .await
    }

    async fn server_for(project: &std::path::Path) -> LspService<AlLsp> {
        let (service, _socket) = LspService::new(AlLsp::new);
        let root = Url::from_file_path(project).unwrap();
        *service.inner().root_uri.write().await = Some(root);
        service
    }

    fn with_config_home<T>(scratch: &std::path::Path, body: impl FnOnce() -> T) -> T {
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", scratch);
        let result = body();
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        result
    }

    /// Two passes with no file change walk the probing tree once and read the
    /// repository once. Before the cache each pass did both.
    #[test]
    #[serial_test::serial]
    fn two_passes_with_no_change_read_the_repository_once() {
        let scratch = tempfile::tempdir().unwrap();
        let project = project_with_probing_path();
        let work = with_config_home(scratch.path(), || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let service = server_for(project.path()).await;
                let server = service.inner();
                let first = pass(server, project.path()).await;
                let second = pass(server, project.path()).await;
                assert_eq!(first, second);
                server.trust_cache.work()
            })
        });
        assert_eq!(
            work,
            TrustWork {
                probing_walks: 2,
                analyzer_searches: 1,
                repository_reads: 1,
            },
            "the first pass gates (one walk for the check, one for the gate), the second reuses both"
        );
    }

    /// A settings file edited between two passes is seen by the second pass,
    /// with no watched file event: its stamp is part of the check that runs
    /// on every pass.
    #[test]
    #[serial_test::serial]
    fn a_changed_settings_file_is_seen_on_the_next_pass() {
        let scratch = tempfile::tempdir().unwrap();
        let project = project_with_probing_path();
        let work = with_config_home(scratch.path(), || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let service = server_for(project.path()).await;
                let server = service.inner();
                pass(server, project.path()).await.ok();
                let before = server.trust_cache.work();
                std::fs::write(
                    project.path().join(".vscode/settings.json"),
                    r#"{"al.assemblyProbingPaths": ["./probe", "./other"]}"#,
                )
                .unwrap();
                pass(server, project.path()).await.ok();
                (before, server.trust_cache.work())
            })
        });
        let (before, after) = work;
        assert_eq!(
            after.analyzer_searches,
            before.analyzer_searches + 1,
            "the second pass did not search again after the settings change"
        );
        assert_eq!(after.repository_reads, before.repository_reads + 1);
    }

    /// A watched file event clears the cache, so the next pass walks the
    /// probing tree and searches again.
    #[test]
    #[serial_test::serial]
    fn a_watched_file_event_clears_the_trust_cache() {
        let scratch = tempfile::tempdir().unwrap();
        let project = project_with_probing_path();
        let (before, after) = with_config_home(scratch.path(), || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let service = server_for(project.path()).await;
                let server = service.inner();
                server
                    .workspace_init_state
                    .send_replace(WorkspaceInitState::Ready);
                pass(server, project.path()).await.ok();
                let before = server.trust_cache.work();
                service
                    .inner()
                    .did_change_watched_files(DidChangeWatchedFilesParams {
                        changes: vec![FileEvent {
                            uri: Url::from_file_path(project.path().join("probe/Helper.dll"))
                                .unwrap(),
                            typ: FileChangeType::CHANGED,
                        }],
                    })
                    .await;
                pass(server, project.path()).await.ok();
                (before, server.trust_cache.work())
            })
        });
        assert_eq!(after.probing_walks, before.probing_walks + 1);
        assert_eq!(after.analyzer_searches, before.analyzer_searches + 1);
    }

    /// The trust cache work of one pass, an event for `changed`, and a
    /// second pass.
    fn work_around_event(
        changed: &str,
    ) -> (
        crate::server::trust_cache::TrustWork,
        crate::server::trust_cache::TrustWork,
    ) {
        let scratch = tempfile::tempdir().unwrap();
        let project = project_with_probing_path();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        let changed = project.path().join(changed);
        with_config_home(scratch.path(), || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let service = server_for(project.path()).await;
                let server = service.inner();
                server
                    .workspace_init_state
                    .send_replace(WorkspaceInitState::Ready);
                pass(server, project.path()).await.ok();
                let before = server.trust_cache.work();
                server
                    .did_change_watched_files(DidChangeWatchedFilesParams {
                        changes: vec![FileEvent {
                            uri: Url::from_file_path(&changed).unwrap(),
                            typ: FileChangeType::CHANGED,
                        }],
                    })
                    .await;
                pass(server, project.path()).await.ok();
                (before, server.trust_cache.work())
            })
        })
    }

    /// An editor save of an ordinary `.al` file keeps the probing stamp and
    /// the resolved analyzers.
    #[test]
    #[serial_test::serial]
    fn a_saved_al_file_causes_no_new_probe() {
        let (before, after) = work_around_event("src/Customer.al");
        assert_eq!(after.probing_walks, before.probing_walks);
        assert_eq!(after.analyzer_searches, before.analyzer_searches);
    }

    /// An `.al` file under a probing path is part of the probing stamp.
    #[test]
    #[serial_test::serial]
    fn an_al_file_under_a_probing_path_clears_the_trust_cache() {
        let (before, after) = work_around_event("probe/Helper.al");
        assert_eq!(after.probing_walks, before.probing_walks + 1);
    }

    /// Each server keeps the fingerprint its own configuration was gated at.
    #[test]
    #[serial_test::serial]
    fn two_servers_keep_their_own_gated_fingerprint() {
        let scratch = tempfile::tempdir().unwrap();
        let first_project = project_with_probing_path();
        let second_project = project_with_probing_path();
        let (before, after) = with_config_home(scratch.path(), || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let first = server_for(first_project.path()).await;
                let second = server_for(second_project.path()).await;
                first.inner().refresh_trust().await;
                let before = first.inner().trust_cache.work();
                // With one fingerprint per process, the second server's gate
                // made the first one read its gate again here.
                second.inner().refresh_trust().await;
                first.inner().refresh_trust().await;
                (before, first.inner().trust_cache.work())
            })
        });
        assert_eq!(before, after, "the first server read its gate again");
    }
}

/// Requests that arrive while a settings update holds the configuration
/// writer. Each test holds the writer the way `did_change_configuration`
/// holds it during a publication and then sends the request.
#[cfg(test)]
mod settings_race_tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::time::Duration;

    const SORT_SOURCE: &str = "codeunit 50100 \"Sort\"\n{\n    procedure Zebra()\n    begin\n    end;\n\n    procedure Apple()\n    begin\n    end;\n}\n";

    fn ready_server_with(
        source: &str,
        path: &str,
    ) -> (LspService<AlLsp>, tower_lsp::ClientSocket, Url) {
        let (service, socket) = LspService::new(AlLsp::new);
        let uri = Url::parse(path).unwrap();
        {
            let server = service.inner();
            server
                .workspace_init_state
                .send_replace(WorkspaceInitState::Ready);
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), source.to_string(), 1)
                .unwrap();
        }
        (service, socket, uri)
    }

    /// A service past `initialize`, so the client half may send requests
    /// such as `workspace/applyEdit`.
    async fn initialized_service() -> (LspService<AlLsp>, tower_lsp::ClientSocket) {
        use tower_service::Service;
        let (mut service, socket) = LspService::new(AlLsp::new);
        let initialize = tower_lsp::jsonrpc::Request::build("initialize")
            .id(1)
            .params(serde_json::json!({ "capabilities": {} }))
            .finish();
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        service.call(initialize).await.unwrap();
        service
            .inner()
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);
        (service, socket)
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

    fn inlay_params(uri: &Url) -> InlayHintParams {
        InlayHintParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
            range: Range::new(Position::new(0, 0), Position::new(20, 0)),
            work_done_progress_params: Default::default(),
        }
    }

    /// With code actions turned off, a settings update that changes another
    /// value must not make a code action request offer actions. The request
    /// used to read the setting with `try_read` and treat a held writer as
    /// "enabled".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disabled_code_actions_stay_off_while_another_setting_is_published() {
        let (service, _socket, uri) =
            ready_server_with(SORT_SOURCE, "file:///tmp/settings_race/Sort.al");
        let server = service.inner();
        server.workspace.config.write().await.enable_code_actions = false;
        assert!(
            server
                .code_action(code_action_params(&uri))
                .await
                .unwrap()
                .is_none(),
            "code actions are off before the update"
        );

        let mut writer = server.workspace.config.write().await;
        let request = server.code_action(code_action_params(&uri));
        tokio::pin!(request);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut request).await;
        if let Ok(result) = early {
            assert!(
                result.unwrap().is_none(),
                "a request during the update offered actions although they are off"
            );
            return;
        }
        writer.inlay_hints.return_types = !writer.inlay_hints.return_types;
        drop(writer);
        assert!(request.await.unwrap().is_none());
    }

    /// `al.formatFile` used to read the formatting settings with `try_read`
    /// and return without formatting when an update held the writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn format_file_command_waits_for_settings_and_formats() {
        let (service, mut socket) = initialized_service().await;
        let server = service.inner();
        let uri = Url::parse("file:///tmp/settings_race/Fmt.al").unwrap();
        server
            .workspace
            .documents
            .open_with_client_version(
                uri.clone(),
                "codeunit 50100 Fmt {procedure A() begin end;}".into(),
                1,
            )
            .unwrap();
        let edits = Arc::new(std::sync::Mutex::new(0usize));
        let seen = Arc::clone(&edits);
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                if message.method() == "workspace/applyEdit" {
                    *seen.lock().unwrap() += 1;
                    if let Some(id) = message.id().cloned() {
                        let reply = tower_lsp::jsonrpc::Response::from_ok(
                            id,
                            serde_json::json!({ "applied": true }),
                        );
                        let _ = socket.send(reply).await;
                    }
                }
            }
        });

        let writer = server.workspace.config.write().await;
        let request = server.execute_command(ExecuteCommandParams {
            command: "al.formatFile".into(),
            arguments: vec![serde_json::json!(uri.as_str())],
            work_done_progress_params: Default::default(),
        });
        tokio::pin!(request);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut request).await;
        drop(writer);
        if early.is_err() {
            tokio::time::timeout(Duration::from_secs(10), request)
                .await
                .expect("the command finishes once the update is published")
                .unwrap();
        }
        assert_eq!(
            *edits.lock().unwrap(),
            1,
            "the format command sent no edit for an unformatted file"
        );
    }

    /// An edit typed while `al.formatFile` waits for a settings update is in
    /// the text the command formats, so the edit it sends carries that
    /// version. It carried the version from before the wait, and the client
    /// refused the edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn format_file_command_sends_the_version_of_the_text_it_formatted() {
        let (service, mut socket) = initialized_service().await;
        let server = service.inner();
        let uri = Url::parse("file:///tmp/settings_race/FmtVersion.al").unwrap();
        server
            .versioned_edits
            .store(true, std::sync::atomic::Ordering::Relaxed);
        server
            .workspace
            .documents
            .open_with_client_version(
                uri.clone(),
                "codeunit 50100 Fmt {procedure A() begin end;}".into(),
                1,
            )
            .unwrap();
        let versions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&versions);
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                if message.method() == "workspace/applyEdit" {
                    let value = serde_json::to_value(&message).unwrap();
                    seen.lock().unwrap().push(
                        value
                            .pointer("/params/edit/documentChanges/0/textDocument/version")
                            .cloned(),
                    );
                    if let Some(id) = message.id().cloned() {
                        let reply = tower_lsp::jsonrpc::Response::from_ok(
                            id,
                            serde_json::json!({ "applied": true }),
                        );
                        let _ = socket.send(reply).await;
                    }
                }
            }
        });

        let writer = server.workspace.config.write().await;
        let request = server.execute_command(ExecuteCommandParams {
            command: "al.formatFile".into(),
            arguments: vec![serde_json::json!(uri.as_str())],
            work_done_progress_params: Default::default(),
        });
        tokio::pin!(request);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut request).await;
        assert!(early.is_err(), "the command did not wait for the update");
        server
            .workspace
            .documents
            .apply_versioned_changes_and_get(
                &uri,
                2,
                &[al_source::documents::TextChange {
                    range: None,
                    text: "codeunit 50100 Fmt {procedure B() begin end;}".into(),
                }],
            )
            .unwrap();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the command finishes once the update is published")
            .unwrap();
        assert_eq!(
            *versions.lock().unwrap(),
            vec![Some(serde_json::json!(2))],
            "the edit must carry the version of the formatted text"
        );
    }

    /// A client cancel reaches a request that waits for the configuration
    /// writer, and neither the cancelled request nor the writer is stuck.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_request_waiting_for_settings_releases_cleanly() {
        use tower_lsp::jsonrpc::{ErrorCode, Id, Request};
        use tower_service::Service;

        let (mut service, mut socket) = initialized_service().await;
        tokio::spawn(async move { while socket.next().await.is_some() {} });
        let uri = Url::parse("file:///tmp/settings_race/Add.al").unwrap();
        {
            let server = service.inner();
            server
                .workspace
                .documents
                .open(
                    uri.clone(),
                    "codeunit 50100 Test { procedure Add(First: Integer) begin end; procedure Run() begin Add(1); end; }".into(),
                )
                .unwrap();
        }
        let config = Arc::clone(&service.inner().workspace);
        let writer = config.config.write().await;

        let hint = Request::build("textDocument/inlayHint")
            .id(2)
            .params(serde_json::to_value(inlay_params(&uri)).unwrap())
            .finish();
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let pending = tokio::spawn(service.call(hint));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!pending.is_finished(), "the request waits for the writer");

        let cancel = Request::build("$/cancelRequest")
            .params(serde_json::json!({ "id": 2 }))
            .finish();
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        service.call(cancel).await.unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .expect("the cancel ends the waiting request")
            .unwrap()
            .unwrap()
            .expect("a cancelled request still gets a response");
        assert_eq!(response.id(), &Id::Number(2));
        assert_eq!(
            response.error().map(|error| error.code),
            Some(ErrorCode::RequestCancelled)
        );

        drop(writer);
        drop(
            tokio::time::timeout(Duration::from_secs(5), config.config.write())
                .await
                .expect("a later writer is not blocked by the cancelled reader"),
        );
        let hint = Request::build("textDocument/inlayHint")
            .id(3)
            .params(serde_json::to_value(inlay_params(&uri)).unwrap())
            .finish();
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), service.call(hint))
            .await
            .expect("a later request is answered")
            .unwrap()
            .unwrap();
        assert!(response.error().is_none(), "{response:?}");
    }

    /// Shutdown finishes while a request waits for a configuration writer
    /// that does not let go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_finishes_while_a_request_waits_for_settings() {
        let (service, mut socket, uri) = ready_server_with(
            "codeunit 50100 Test { procedure Add(First: Integer) begin end; procedure Run() begin Add(1); end; }",
            "file:///tmp/settings_race/Shutdown.al",
        );
        tokio::spawn(async move { while socket.next().await.is_some() {} });
        let server = service.inner();
        let _stuck = server.workspace.config.write().await;
        let hint = server.inlay_hint(inlay_params(&uri));
        tokio::pin!(hint);
        assert!(futures::poll!(&mut hint).is_pending());
        tokio::time::timeout(Duration::from_secs(10), server.shutdown())
            .await
            .expect("shutdown does not wait for the settings writer")
            .unwrap();
    }

    /// Requests that read no settings are answered while a settings writer
    /// is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_without_settings_are_answered_while_settings_are_held() {
        let (service, _socket, uri) =
            ready_server_with(SORT_SOURCE, "file:///tmp/settings_race/Unrelated.al");
        let server = service.inner();
        let _held = server.workspace.config.write().await;
        let within = Duration::from_secs(5);
        let symbols = tokio::time::timeout(
            within,
            server.document_symbol(DocumentSymbolParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }),
        )
        .await
        .expect("documentSymbol does not wait for the settings writer")
        .unwrap();
        assert!(symbols.is_some());
        let folds = tokio::time::timeout(
            within,
            server.folding_range(FoldingRangeParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }),
        )
        .await
        .expect("foldingRange does not wait for the settings writer")
        .unwrap();
        assert!(folds.is_some_and(|folds| !folds.is_empty()));
    }
}

mod inlay_hint_refresh_tests {
    use super::*;

    /// Turning `al.inlayHints.parameterNames` off in the editor settings left
    /// the hints on screen until the file was edited, because the server did
    /// not ask the client to request them again.
    #[tokio::test]
    async fn a_configuration_change_asks_the_client_for_new_inlay_hints() {
        use futures::StreamExt;
        use tower_service::Service;
        let (mut service, mut socket) = LspService::new(AlLsp::new);
        let (found_tx, found_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut found_tx = Some(found_tx);
            while let Some(message) = socket.next().await {
                if message.method() == "workspace/inlayHint/refresh" {
                    if let Some(tx) = found_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        });
        // The client takes requests from the server only after `initialize`,
        // and the capability comes from it.
        futures::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .params(serde_json::json!({
                "capabilities": {"workspace": {"inlayHint": {"refreshSupport": true}}}
            }))
            .id(1)
            .finish();
        let response = service.call(request).await.unwrap().unwrap();
        assert!(response.is_ok(), "{response:?}");
        let server = service.inner();
        server
            .workspace_init_state
            .send_replace(WorkspaceInitState::Ready);

        server
            .did_change_configuration(DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "al": {"inlayHints": {"parameterNames": false}}
                }),
            })
            .await;

        assert!(
            !server
                .workspace
                .config
                .read()
                .await
                .inlay_hints
                .parameter_names,
            "the setting is applied"
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), found_rx)
            .await
            .expect("the client is asked to refresh its inlay hints")
            .unwrap();
    }
}
