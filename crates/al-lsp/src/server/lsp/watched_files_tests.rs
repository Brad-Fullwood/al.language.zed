use super::*;

#[tokio::test]
async fn watched_batch_preserves_percent_encoded_open_buffer() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let opened = root.join("Part(1).al");
    let closed = root.join("Other.al");
    let buffer = "codeunit 50100 DirtyParen\n{\n}\n";
    let other = "codeunit 50101 Recreated\n{\n}\n";
    std::fs::write(&opened, "codeunit 50100 DiskParen\n{\n}\n").unwrap();
    std::fs::write(&closed, other).unwrap();

    let (service, _socket) = LspService::new(AlLsp::new);
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(&root).unwrap());
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let uri = Url::from_file_path(&opened).unwrap();
    let encoded = Url::parse(&uri.as_str().replace("(1)", "%281%29")).unwrap();
    assert_ne!(encoded, uri);
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(encoded, "al".into(), 2, buffer.into()),
        })
        .await;
    let index = &server.workspace.file_index;
    assert!(index.holds_text(&opened, buffer));

    let recreated = Url::from_file_path(&closed).unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![
                FileEvent::new(uri, FileChangeType::CHANGED),
                FileEvent::new(recreated.clone(), FileChangeType::DELETED),
                FileEvent::new(recreated, FileChangeType::CREATED),
            ],
        })
        .await;
    assert!(index.holds_text(&closed, other));
    assert!(index.holds_text(&opened, buffer));
}

#[tokio::test]
async fn watched_sibling_sources_follow_scan_scope_and_preserve_open_buffers() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let manifest = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Test","publisher":"Test","version":"1.0.0.0"}"#;
    for folder in [
        "A",
        "B",
        ".hidden",
        "node_modules",
        "other/nested",
        "broken",
        "loose",
    ] {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        match folder {
            "loose" => (),
            "broken" => std::fs::write(dir.join("app.json"), "{").unwrap(),
            _ => std::fs::write(dir.join("app.json"), manifest).unwrap(),
        }
    }
    let (service, mut socket) = LspService::new(AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    let uri = Url::from_directory_path(&root).unwrap();
    *server.root_uri.write().await = Some(uri.clone());
    // Discovery uses directory order. Always exercise the non-selected app.
    let selected = al_project::project::find_project(&root).unwrap().root;
    let sibling = if selected == root.join("A") {
        root.join("B")
    } else {
        root.join("A")
    };
    let saved = sibling.join("Saved.al");
    let opened = sibling.join("Open.al");
    let added = sibling.join("New.AL");
    let old = "codeunit 50100 Original { }";
    let new = "codeunit 50100 Changed { }";
    let dirty = "codeunit 50101 Unsaved { }";
    std::fs::write(&saved, old).unwrap();
    std::fs::write(&opened, "codeunit 50101 Disk { }").unwrap();
    workspace::initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(uri),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    )
    .await
    .unwrap();
    let index = &server.workspace.file_index;
    assert!(index.holds_text(&saved, old));
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                Url::from_file_path(&opened).unwrap(),
                "al".into(),
                2,
                dirty.into(),
            ),
        })
        .await;

    let event =
        |path: &std::path::Path, typ| FileEvent::new(Url::from_file_path(path).unwrap(), typ);
    std::fs::write(&saved, new).unwrap();
    std::fs::write(&added, "codeunit 50102 Added { }").unwrap();
    let mut changes = vec![
        event(&saved, FileChangeType::CHANGED),
        event(&opened, FileChangeType::CHANGED),
        event(&added, FileChangeType::CREATED),
    ];
    let ignored = [
        root.join("Loose.al"),
        root.join("loose/File.al"),
        root.join("other/nested/File.al"),
        root.join("broken/File.al"),
        root.join(".hidden/File.al"),
        root.join("node_modules/File.al"),
        sibling.join(".alpackages/File.al"),
        sibling.join("node_modules/File.al"),
    ];
    for path in &ignored {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "codeunit 50200 Ignored { }").unwrap();
        changes.push(event(path, FileChangeType::CREATED));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sibling, root.join("Alias")).unwrap();
        changes.push(event(&root.join("Alias/Saved.al"), FileChangeType::CHANGED));
    }
    server
        .did_change_watched_files(DidChangeWatchedFilesParams { changes })
        .await;
    assert!(index.holds_text(&saved, new));
    assert!(index.holds_text(&opened, dirty));
    assert!(index.holds_text(&added, "codeunit 50102 Added { }"));
    assert_eq!(index.len(), 3);
    std::fs::remove_file(&saved).unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![
                event(&saved, FileChangeType::DELETED),
                event(&opened, FileChangeType::DELETED),
            ],
        })
        .await;
    assert!(index.cached_parse_entry(&saved).is_none());
    assert!(index.holds_text(&opened, dirty));

    // A manifest alone can remove or restore an entire tree of sources.
    let app = sibling.join("app.json");
    std::fs::remove_file(&app).unwrap();
    let removal = DidChangeWatchedFilesParams {
        changes: vec![event(&app, FileChangeType::DELETED)],
    };
    {
        let cancelled = server.did_change_watched_files(removal.clone());
        tokio::pin!(cancelled);
        pause_after_staging(server, cancelled.as_mut()).await;
    }
    assert!(server.watched.lock().unwrap().1.is_empty());
    assert!(index.holds_text(&added, "codeunit 50102 Added { }"));
    // A newer source event registers before discovering that B is excluded.
    // Publish the manifest removal while that registration is still live.
    let removing = server.did_change_watched_files(removal);
    tokio::pin!(removing);
    pause_after_staging(server, removing.as_mut()).await;
    let ignored = server.did_change_watched_files(DidChangeWatchedFilesParams {
        changes: vec![event(&added, FileChangeType::CHANGED)],
    });
    tokio::pin!(ignored);
    pause_after_staging(server, ignored.as_mut()).await;
    removing.await;
    assert!(server.watched.lock().unwrap().1.contains_key(&added));
    ignored.await;
    assert!(index.cached_parse_entry(&added).is_none());
    assert!(index.holds_text(&opened, dirty));
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(Url::from_file_path(&opened).unwrap()),
        })
        .await;
    assert!(index.cached_parse_entry(&opened).is_none());

    std::fs::write(&app, manifest).unwrap();
    let restore = server.did_change_watched_files(DidChangeWatchedFilesParams {
        changes: vec![event(&app, FileChangeType::CREATED)],
    });
    tokio::pin!(restore);
    pause_after_staging(server, restore.as_mut()).await;
    // Keep the older future unpolled until the newer batch has published
    // and dropped its registration. Both index snapshots of added are None.
    std::fs::remove_file(&added).unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![event(&added, FileChangeType::DELETED)],
        })
        .await;
    restore.await;
    assert!(index.cached_parse_entry(&added).is_none());
    assert!(index.holds_text(&opened, "codeunit 50101 Disk { }"));
    // A valid source event may arrive before the restored manifest event.
    std::fs::remove_file(&app).unwrap();
    let obsolete = server.did_change_watched_files(DidChangeWatchedFilesParams {
        changes: vec![event(&app, FileChangeType::DELETED)],
    });
    tokio::pin!(obsolete);
    pause_after_staging(server, obsolete.as_mut()).await;
    std::fs::write(&app, manifest).unwrap();
    std::fs::write(&opened, new).unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![event(&opened, FileChangeType::CHANGED)],
        })
        .await;
    obsolete.await;
    assert!(index.holds_text(&opened, new));
    assert_eq!(
        server.workspace.project.read().await.as_ref().unwrap().root,
        selected
    );
}

async fn pause_after_staging(server: &AlLsp, batch: impl std::future::Future<Output = ()>) {
    let pause = crate::server::cancel::test_pause::pause_workspace(&server.workspace);
    tokio::select! {
        () = batch => panic!("batch did not pause"),
        () = async {
            while pause.arrived() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        } => {},
        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("watcher did not reach staging"),
    }
}

#[test]
fn watched_sibling_selected_app_addition_obeys_combined_limit() {
    use al_source::file_index::{ScanError, MAX_WORKSPACE_FILES};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let selected = root.join("A");
    let state = al_workspace::Workspace::new();
    // Only the source inventory is needed for this preflight.
    for i in 0..MAX_WORKSPACE_FILES {
        let app = if i % 2 == 0 { "A" } else { "B" };
        state
            .file_index
            .files
            .insert(root.join(app).join(format!("{i}.al")), String::new());
    }
    let mut events = vec![(selected.join("Added.al"), false)];
    assert!(matches!(
        watched_files::filter(&state, Some(&selected), Some(root), None, &mut events),
        Err(ScanError::FileLimit { .. })
    ));
    let folders = [selected.clone(), root.join("B")];
    let mut secondary = vec![(folders[1].join("Added.al"), false)];
    assert!(matches!(
        watched_files::filter(
            &state,
            Some(&selected),
            Some(&selected),
            Some(&folders),
            &mut secondary
        ),
        Err(ScanError::FileLimit { .. })
    ));
}

#[test]
fn watched_sibling_rootless_uses_startup_working_directory() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(watched_files::workspace_root(None), Some(cwd));
    let remote = Url::parse("untitled:workspace").unwrap();
    assert_eq!(watched_files::workspace_root(Some(&remote)), None);
}

#[tokio::test]
async fn watched_sibling_publication_counts_a_buffer_opened_during_removal() {
    use al_source::file_index::MAX_WORKSPACE_FILES;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let selected = root.join("A");
    let sibling = root.join("B");
    std::fs::create_dir(&selected).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(selected.join("app.json"), r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Test","publisher":"Test","version":"1.0.0.0"}"#).unwrap();
    let (service, mut socket) = LspService::new(AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(&root).unwrap());
    *server.workspace.project.write().await =
        Some(al_project::project::find_project(&root).unwrap());
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Ready);
    let index = &server.workspace.file_index;
    let opened = sibling.join("Open.al");
    let added = selected.join("New.al");
    std::fs::write(&added, "codeunit 50102 Added { }").unwrap();
    index.add_file(opened.clone(), "codeunit 50101 Disk { }".into());
    for i in 1..MAX_WORKSPACE_FILES {
        index
            .files
            .insert(selected.join(format!("{i}.al")), String::new());
    }
    let changes = DidChangeWatchedFilesParams {
        changes: vec![
            FileEvent::new(
                Url::from_file_path(sibling.join("app.json")).unwrap(),
                FileChangeType::DELETED,
            ),
            FileEvent::new(
                Url::from_file_path(&added).unwrap(),
                FileChangeType::CREATED,
            ),
        ],
    };
    let watch = server.did_change_watched_files(changes.clone());
    tokio::pin!(watch);
    pause_after_staging(server, watch.as_mut()).await;
    let dirty = "codeunit 50101 Dirty { }";
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                Url::from_file_path(&opened).unwrap(),
                "al".into(),
                1,
                dirty.into(),
            ),
        })
        .await;
    watch.await;
    assert!(index.holds_text(&opened, dirty));
    assert_eq!(index.len(), MAX_WORKSPACE_FILES);
    assert!(!index.files.contains_key(&added));

    // The same batch fits once a different source leaves the inventory.
    index.remove_file(&selected.join("1.al"));
    server.did_change_watched_files(changes).await;
    assert!(index.holds_text(&opened, dirty));
    assert!(index.files.contains_key(&added));
    assert_eq!(index.len(), MAX_WORKSPACE_FILES);
}

#[tokio::test]
async fn multi_root_indexes_only_explicit_folders_before_open_and_keeps_primary() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let a = root.join("North");
    let b = root.join("South");
    let sentinel = root.join("Unrelated");
    for (i, app) in [&a, &b, &sentinel].into_iter().enumerate() {
        std::fs::create_dir_all(app.join("src")).unwrap();
        let name = app.file_name().unwrap().to_str().unwrap();
        let manifest = serde_json::json!({
            "id": format!("00000000-0000-0000-0000-{i:012}"),
            "name": name, "publisher": "Test", "version": "1.0.0.0"
        });
        std::fs::write(app.join("app.json"), manifest.to_string()).unwrap();
        std::fs::write(
            app.join("src/File.al"),
            format!("codeunit {} {name} {{ }}", 50100 + i),
        )
        .unwrap();
    }
    std::fs::write(root.join("Loose.al"), "codeunit 50103 Loose { }").unwrap();

    // A legacy rootUri may even be the common parent. Its project choice
    // stays unchanged, but it must not widen the explicit source list.
    for (first, second, requested) in [(&a, &b, Some(&a)), (&b, &a, None), (&a, &b, Some(&root))] {
        let (service, mut socket) = LspService::new(AlLsp::new);
        tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
        let server = service.inner();
        let primary = requested.unwrap_or(first);
        let selected = al_project::project::find_project(primary).unwrap().root;
        let primary = Url::from_directory_path(primary).unwrap();
        let mut folders: Vec<_> = [
            first.clone(),
            second.join("src"),
            second.clone(),
            first.clone(),
        ]
        .into_iter()
        .map(|path| WorkspaceFolder {
            uri: Url::from_directory_path(path).unwrap(),
            name: "Synthetic".into(),
        })
        .collect();
        folders.push(WorkspaceFolder {
            uri: Url::parse("untitled:remote").unwrap(),
            name: "Remote".into(),
        });
        server
            .initialize(InitializeParams {
                root_uri: requested.map(|_| primary.clone()),
                workspace_folders: Some(folders),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(server.root_uri.read().await.as_ref(), Some(&primary));
        assert_eq!(
            server.init_controls.source_folders.get().unwrap().as_ref(),
            &[a.clone(), b.clone()]
        );
        workspace::initialize_workspace(
            Arc::clone(&server.workspace),
            server.client.clone(),
            Some(primary),
            Some(server.workspace_init_state.clone()),
            None,
            &server.init_controls,
        )
        .await
        .unwrap();
        let mut names: Vec<_> = workspace::handle_workspace_symbol(&server.workspace, "")
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect();
        names.sort();
        assert_eq!(names, ["North", "South"]);
        assert_eq!(
            server.workspace.project.read().await.as_ref().unwrap().root,
            selected
        );
    }
}

#[tokio::test]
async fn multi_root_watches_secondary_and_restores_only_in_scope_after_edits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let a = root.join("A");
    let b = root.join("B");
    let sentinel = root.join("C/File.al");
    for path in [&a, &b, &root.join("C")] {
        std::fs::create_dir(path).unwrap();
    }
    let service = start_explicit_folders([&a, &b], None).await;
    let server = service.inner();
    let saved = b.join("File.al");
    let disk = "codeunit 50100 Saved { }";
    let dirty = "codeunit 50100 Dirty { }";
    let latest = "codeunit 50100 Latest { }";
    let index = &server.workspace.file_index;
    let notify = |typ| {
        server.did_change_watched_files(DidChangeWatchedFilesParams {
            changes: [&saved, &sentinel]
                .into_iter()
                .map(|path| FileEvent::new(Url::from_file_path(path).unwrap(), typ))
                .collect(),
        })
    };
    for path in [&saved, &sentinel] {
        std::fs::write(path, disk).unwrap();
    }
    notify(FileChangeType::CREATED).await;
    assert!(index.holds_text(&saved, disk));
    assert!(!index.files.contains_key(&sentinel));
    for path in [&saved, &sentinel] {
        let uri = Url::from_file_path(path).unwrap();
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "al".into(), 1, disk.into()),
            })
            .await;
        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: dirty.into(),
                }],
            })
            .await;
        std::fs::write(path, latest).unwrap();
        notify(FileChangeType::CHANGED).await;
        assert!(index.holds_text(path, dirty));
        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier::new(uri),
            })
            .await;
        assert!(index.holds_text(&saved, latest));
        assert!(!index.files.contains_key(&sentinel));
    }
    std::fs::remove_file(&saved).unwrap();
    notify(FileChangeType::DELETED).await;
    assert!(!index.files.contains_key(&saved));
}

async fn start_explicit_folders<const N: usize>(
    roots: [&std::path::Path; N],
    root_uri: Option<Url>,
) -> LspService<AlLsp> {
    let (service, mut socket) = LspService::new(AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    let folders = roots
        .into_iter()
        .map(|path| WorkspaceFolder {
            uri: Url::from_directory_path(path).unwrap(),
            name: "Synthetic".into(),
        })
        .collect();
    server
        .initialize(InitializeParams {
            root_uri,
            workspace_folders: Some(folders),
            ..Default::default()
        })
        .await
        .unwrap();
    let primary = server.root_uri.read().await.clone();
    workspace::initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        primary,
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    )
    .await
    .unwrap();
    service
}

#[tokio::test]
async fn multi_root_overlapping_folders_never_expand_to_the_command_project() {
    let directory = tempfile::tempdir().unwrap();
    let app = directory.path().canonicalize().unwrap();
    let src = app.join("src");
    let feature = src.join("Feature");
    std::fs::create_dir_all(&feature).unwrap();
    std::fs::create_dir(app.join("tests")).unwrap();
    std::fs::write(app.join("app.json"), r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Test","publisher":"Test","version":"1.0.0.0"}"#).unwrap();
    let outer = app.join("tests/Outer.al");
    let inner = feature.join("Inner.al");
    std::fs::write(&outer, "codeunit 50100 Outer { }").unwrap();
    std::fs::write(&inner, "codeunit 50101 Inner { }").unwrap();
    std::fs::write(src.join("Base.al"), "codeunit 50102 BaseApp { }").unwrap();
    for (first, second) in [(&src, &feature), (&feature, &src)] {
        for root_uri in [None, Some(Url::from_directory_path(first).unwrap())] {
            let service = start_explicit_folders([first, second], root_uri).await;
            let server = service.inner();
            let index = &server.workspace.file_index;
            assert_eq!(
                server.workspace.project.read().await.as_ref().unwrap().root,
                app
            );
            assert_eq!(index.len(), 2);
            assert!(index.files.contains_key(&inner));
            server
                .did_change_watched_files(DidChangeWatchedFilesParams {
                    changes: vec![FileEvent::new(
                        Url::from_file_path(&outer).unwrap(),
                        FileChangeType::CHANGED,
                    )],
                })
                .await;
            assert!(!index.files.contains_key(&outer));
        }
    }
}

#[test]
fn reindex_disk_race_late_startup_failure_keeps_newer_ready() {
    let (state, _) = watch::channel(WorkspaceInitState::Initializing);
    state.send_replace(WorkspaceInitState::Ready);
    assert!(!fail_startup(&state, "older scan failed".into()));
    assert_eq!(*state.borrow(), WorkspaceInitState::Ready);
}

#[tokio::test]
async fn reindex_disk_race_startup_recovers_after_two_clean_closes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (service, mut socket) = LspService::new(AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    let primary = Url::from_directory_path(&root).unwrap();
    *server.root_uri.write().await = Some(primary.clone());
    let mut tabs = Vec::new();
    for i in 0..2 {
        let path = root.join(format!("Clean{i}.al"));
        let text = format!("codeunit 5010{i} Clean{i} {{ }}");
        std::fs::write(&path, &text).unwrap();
        let uri = Url::from_file_path(path).unwrap();
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "al".into(), 1, text),
            })
            .await;
        tabs.push(uri);
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    server.init_controls.before_publish.set(tx).unwrap();
    let startup = workspace::initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(primary),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    );
    tokio::pin!(startup);
    let mut attempts = 0;
    loop {
        let resume = tokio::select! {
            result = &mut startup => { result.unwrap(); break; },
            pause = rx.recv() => pause.unwrap(),
        };
        attempts += 1;
        assert!(attempts <= 3);
        if let Some(uri) = tabs.pop() {
            server
                .did_close(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier::new(uri),
                })
                .await;
        }
        resume.send(()).unwrap();
    }
    assert_eq!(attempts, 3);
    assert_eq!(
        *server.workspace_init_state.borrow(),
        WorkspaceInitState::Ready
    );
    assert_eq!(server.workspace.file_index.len(), 2);
}

#[tokio::test]
async fn reindex_disk_race_one_manifest_batch_costs_one_retry() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let other = root.join("Other");
    std::fs::create_dir(&other).unwrap();
    let manifest = root.join("app.json");
    let original = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Before","publisher":"Test","version":"1.0.0.0"}"#;
    std::fs::write(&manifest, original).unwrap();
    let removed = root.join("Missed.al");
    std::fs::write(&removed, "codeunit 50101 Missed { }").unwrap();
    let primary = Url::from_directory_path(&root).unwrap();
    let service = start_explicit_folders([&root, &other], Some(primary.clone())).await;
    let server = service.inner();
    assert!(server.workspace.file_index.get_content(&removed).is_some());
    std::fs::remove_file(&removed).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    server.init_controls.before_publish.set(tx).unwrap();
    let scan = workspace::initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(primary),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    );
    tokio::pin!(scan);
    let first = tokio::select! {
        result = &mut scan => panic!("scan ended early: {result:?}"),
        pause = rx.recv() => pause.unwrap(),
    };
    std::fs::write(&manifest, original.replace("Before", "AfterEdit")).unwrap();
    let watcher = server.did_change_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent::new(
            Url::from_file_path(manifest).unwrap(),
            FileChangeType::CHANGED,
        )],
    });
    tokio::pin!(watcher);
    pause_after_staging(server, watcher.as_mut()).await;
    assert_eq!(
        server
            .workspace
            .project
            .read()
            .await
            .as_ref()
            .unwrap()
            .app_json
            .name,
        "AfterEdit"
    );
    first.send(()).unwrap();
    // The scan sees the conflict but must wait for the second publication.
    assert!(futures::poll!(scan.as_mut()).is_pending());
    assert!(!server.init_controls.manifest_batches.is_closed());
    assert!(server.init_controls.index_build.try_lock().is_ok());
    watcher.await;
    assert!(server.init_controls.manifest_batches.is_closed());
    let second = tokio::select! {
        result = &mut scan => panic!("missing retry: {result:?}"),
        pause = rx.recv() => pause.unwrap(),
    };
    second.send(()).unwrap();
    tokio::select! {
        result = &mut scan => result.unwrap(),
        _ = rx.recv() => panic!("one notification forced a third scan"),
    }
    assert!(server.workspace.file_index.get_content(&removed).is_none());
    assert_eq!(
        server
            .workspace
            .project
            .read()
            .await
            .as_ref()
            .unwrap()
            .app_json
            .name,
        "AfterEdit"
    );
}

#[tokio::test]
async fn multi_root_selected_manifest_deletion_rediscovers_from_original_parent() {
    selected_manifest_deletion(false).await;
}

#[tokio::test]
async fn reindex_disk_race_cancelled_notification_still_rediscovers_selected_project() {
    selected_manifest_deletion(true).await;
}

async fn selected_manifest_deletion(cancel_notification: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let a = root.join("A");
    let b = root.join("B");
    for (i, path) in [&a, &b].into_iter().enumerate() {
        std::fs::create_dir(path).unwrap();
        let manifest = serde_json::json!({
            "id": format!("00000000-0000-0000-0000-{i:012}"),
            "name": format!("App{i}"), "publisher": "Test", "version": "1.0.0.0"
        });
        std::fs::write(path.join("app.json"), manifest.to_string()).unwrap();
    }
    let confirmation = a.join("Unrelated.al");
    std::fs::write(&confirmation, "codeunit 50102 Unrelated { }").unwrap();
    let primary = Url::from_directory_path(&root).unwrap();
    let service = start_explicit_folders([&a, &b], Some(primary.clone())).await;
    let server = service.inner();
    let selected = server
        .workspace
        .project
        .read()
        .await
        .as_ref()
        .unwrap()
        .root
        .clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    server.init_controls.before_publish.set(tx).unwrap();
    let manifest = selected.join("app.json");
    std::fs::remove_file(&manifest).unwrap();
    let mut watcher = Box::pin(
        server.did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(
                Url::from_file_path(manifest).unwrap(),
                FileChangeType::DELETED,
            )],
        }),
    );
    if cancel_notification {
        pause_after_staging(server, watcher.as_mut()).await;
        // A queued writer excludes new readers. Drop the handler only once
        // its blocking worker has started and is waiting to publish.
        let lock = &server.workspace.generation_lock;
        let reader = lock.read().await;
        tokio::select! {
            () = &mut watcher => panic!("watcher finished before publication"),
            () = async {
                while lock.try_read().is_ok() {
                    tokio::task::yield_now().await;
                }
            } => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("writer never queued"),
        }
        drop(watcher);
        drop(reader);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server.reindex_task.lock().await.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("committed removal lost its rediscovery task");
    } else {
        watcher.await;
    }
    let mut task = server
        .reindex_task
        .lock()
        .await
        .take()
        .expect("selected app removal must reindex");
    let mut attempts = 0;
    loop {
        let resume = tokio::select! {
            result = &mut task => { result.unwrap(); break; },
            pause = rx.recv() => pause.unwrap(),
        };
        attempts += 1;
        assert!(attempts <= 3);
        if attempts <= 2 {
            server
                .did_change_watched_files(DidChangeWatchedFilesParams {
                    changes: vec![FileEvent::new(
                        Url::from_file_path(&confirmation).unwrap(),
                        FileChangeType::CHANGED,
                    )],
                })
                .await;
        }
        resume.send(()).unwrap();
    }
    assert_eq!(attempts, 3);
    assert!(!server
        .init_controls
        .rediscovery_pending
        .load(Ordering::Acquire));
    assert_eq!(server.root_uri.read().await.as_ref(), Some(&primary));
    assert_eq!(
        server.workspace.project.read().await.as_ref().unwrap().root,
        if selected == a { b } else { a }
    );
}

#[tokio::test]
async fn multi_root_watches_enclosing_manifest_without_widening_source_scope() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let app = root.join("A");
    let src = app.join("src");
    let other = root.join("B");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir(&other).unwrap();
    let manifest = app.join("app.json");
    let write_manifest = |symbols: &[&str]| {
        let settings = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "App", "publisher": "Test", "version": "1.0.0.0",
            "preprocessorSymbols": symbols
        });
        std::fs::write(&manifest, settings.to_string()).unwrap();
    };
    write_manifest(&[]);
    std::fs::write(app.join("Outside.al"), "codeunit 50102 Outside { }").unwrap();
    std::fs::write(
        src.join("Route.al"),
        "#if NEWMODE\ncodeunit 50100 Changed { }\n#else\ncodeunit 50100 Original { }\n#endif\n",
    )
    .unwrap();
    let service = start_explicit_folders([&src, &other], None).await;
    let server = service.inner();
    let names = || {
        workspace::handle_workspace_symbol(&server.workspace, "")
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(), ["Original"]);
    write_manifest(&["NEWMODE"]);
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(
                Url::from_file_path(&manifest).unwrap(),
                FileChangeType::CHANGED,
            )],
        })
        .await;
    assert_eq!(names(), ["Changed"]);
}

#[tokio::test]
async fn multi_root_outside_overlay_cannot_evict_a_saved_file_at_the_limit() {
    use al_source::file_index::{GapReason, MAX_WORKSPACE_FILES};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let a = root.join("A");
    let b = root.join("B");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let saved = a.join("Saved.al");
    let outside = root.join("Outside.al");
    let hidden = a.join(".history/Other.al");
    let extra = b.join("Extra.al");
    let text = "codeunit 50100 Saved { }";
    std::fs::write(&saved, text).unwrap();
    let service = start_explicit_folders([&a, &b], None).await;
    let server = service.inner();
    let index = &server.workspace.file_index;
    for i in 1..MAX_WORKSPACE_FILES {
        index.files.insert(b.join(format!("{i}.al")), String::new());
    }
    let open = |path: &std::path::Path| {
        server.did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                Url::from_file_path(path).unwrap(),
                "al".into(),
                1,
                text.into(),
            ),
        })
    };
    let close = |path: &std::path::Path| {
        server.did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(Url::from_file_path(path).unwrap()),
        })
    };
    open(&outside).await;
    open(&hidden).await;
    open(&saved).await;
    assert_eq!(index.len(), MAX_WORKSPACE_FILES + 2);
    close(&saved).await;
    close(&hidden).await;
    close(&outside).await;
    assert!(index.holds_text(&saved, text));
    assert_eq!(index.len(), MAX_WORKSPACE_FILES);
    assert!(index.is_complete());

    // An actual extra saved source must still fail and leave a visible gap.
    std::fs::write(&extra, text).unwrap();
    open(&extra).await;
    close(&extra).await;
    assert_eq!(index.len(), MAX_WORKSPACE_FILES);
    assert!(!index.files.contains_key(&extra));
    assert_eq!(index.gaps()[0].reason, GapReason::FileLimit);
}

fn ledger_fixture(root: &std::path::Path, id: u32, flag: &str, kind: &str) -> Url {
    // Even the dependency GUID, version and filename match across apps.
    ledger_dependency(
        root,
        id,
        flag,
        kind,
        "44f72e14-33ae-48dc-b10b-b429d75dd6fa",
        50111,
    )
}

fn ledger_dependency(
    root: &std::path::Path,
    id: u32,
    flag: &str,
    kind: &str,
    dep: &str,
    table: u32,
) -> Url {
    use std::io::Write;
    let packages = root.join(".alpackages");
    std::fs::create_dir_all(&packages).unwrap();
    let manifest = serde_json::json!({
        "id": format!("00000000-0000-0000-0000-{id:012}"),
        "name": format!("Client{id}"), "publisher": "Tests", "version": "1.0.0.0",
        "dependencies": [{"id": dep, "name": "Ledgers", "publisher": "Tests", "version": "1.0.0.0"}]
    });
    std::fs::write(root.join("app.json"), manifest.to_string()).unwrap();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("NavxManifest.xml", options).unwrap();
    write!(zip, r#"<?xml version="1.0"?><Package><App Id="{dep}" Name="Ledgers" Publisher="Tests" Version="1.0.0.0" /></Package>"#).unwrap();
    zip.start_file("SymbolReference.json", options).unwrap();
    let symbols = serde_json::json!({"AppId": dep, "Name": "Ledgers", "Publisher": "Tests", "Version": "1.0.0.0", "Tables": [{"Id": table, "Name": "Probe Ledger", "Fields": [
        {"Id": 10, "Name": flag, "TypeDefinition": {"Name": "Boolean"}},
        {"Id": 20, "Name": "SharedValue", "TypeDefinition": {"Name": kind}}
    ]}]});
    zip.write_all(symbols.to_string().as_bytes()).unwrap();
    let mut bytes = b"NAVX".to_vec();
    bytes.resize(40, 0);
    bytes.extend(zip.finish().unwrap().into_inner());
    std::fs::write(packages.join("Ledgers.app"), bytes).unwrap();
    let file = root.join("Probe.al");
    std::fs::write(&file, format!("codeunit {id} Probe{id}\n{{\n    procedure Check()\n    var Entry: Record \"Probe Ledger\"; Value: {kind};\n    begin\n        Value := Entry.SharedValue;\n    end;\n}}")).unwrap();
    Url::from_file_path(file).unwrap()
}

#[tokio::test]
async fn multi_root_references_bind_each_use_to_its_own_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let a = base.join("A");
    let b = base.join("B");
    let first = ledger_fixture(&a, 50101, "OldFlag", "Boolean");
    let second = ledger_dependency(
        &b,
        50102,
        "NewFlag",
        "Boolean",
        "aad621ae-54ba-424e-b721-cd779c419847",
        50112,
    );
    for (uri, flag) in [(&first, "OldFlag"), (&second, "NewFlag")] {
        let path = uri.to_file_path().unwrap();
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "    end;",
            &format!(
                "        Value := Entry.SharedValue;\n        Value := Entry.{flag};\n    end;"
            ),
        );
        std::fs::write(path, text).unwrap();
    }
    for roots in [[&a, &b], [&b, &a]] {
        let service = start_explicit_folders([roots[0], roots[1]], None).await;
        let server = service.inner();
        for uri in [&second, &first] {
            let text = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text, 1)
                .unwrap();
        }
        for uri in [&first, &second] {
            for include_declaration in [false, true] {
                for (line, col, expected) in [
                    (3, 26, vec![3]),
                    (5, 24, vec![5, 6]),
                    (7, 24, vec![7]),
                    (
                        5,
                        18,
                        if include_declaration {
                            vec![3, 5, 6, 7]
                        } else {
                            vec![5, 6, 7]
                        },
                    ),
                ] {
                    let hits = server
                        .references(ReferenceParams {
                            text_document_position: TextDocumentPositionParams {
                                text_document: TextDocumentIdentifier::new(uri.clone()),
                                position: Position::new(line, col),
                            },
                            context: ReferenceContext {
                                include_declaration,
                            },
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap()
                        .unwrap_or_default();
                    assert!(hits.iter().all(|hit| &hit.uri == uri), "{uri} {hits:?}");
                    let mut lines: Vec<_> = hits.iter().map(|hit| hit.range.start.line).collect();
                    lines.sort_unstable();
                    assert_eq!(lines, expected, "{uri} at {line}:{col}");
                }
            }
        }
    }
}

#[tokio::test]
async fn multi_root_references_require_identical_archives_and_keep_navigation_local() {
    for case in ["copy", "hardlink", "different bytes"] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let a = base.join("A");
        let b = base.join("B");
        let first = ledger_fixture(&a, 50101, "OldFlag", "Boolean");
        let second = ledger_fixture(&b, 50102, "OldFlag", "Boolean");
        let original = a.join(".alpackages/Ledgers.app");
        let duplicate = b.join(".alpackages/Ledgers.app");
        std::fs::remove_file(&duplicate).unwrap();
        if case == "hardlink" {
            std::fs::hard_link(&original, &duplicate).unwrap();
        } else {
            let mut bytes = std::fs::read(&original).unwrap();
            if case == "different bytes" {
                // Same manifest, symbols, length and rendered outline. Only
                // a byte in the fixture's NAVX padding differs.
                bytes[12] ^= 1;
            }
            std::fs::write(&duplicate, bytes).unwrap();
        }
        for roots in [[a.as_path(), b.as_path()], [b.as_path(), a.as_path()]] {
            let service = start_explicit_folders(roots, None).await;
            let server = service.inner();
            for uri in [&first, &second] {
                let text = std::fs::read_to_string(uri.to_file_path().unwrap())
                    .unwrap()
                    .replace("    end;", "        Value := Entry.SharedValue;\n    end;");
                // Publish the unsaved second use to the sibling's file index too.
                server
                    .did_open(DidOpenTextDocumentParams {
                        text_document: TextDocumentItem::new(uri.clone(), "al".into(), 1, text),
                    })
                    .await;
            }
            let mut definitions = Vec::new();
            for uri in [&first, &second] {
                let position = Position::new(5, 24);
                for (point, lines, shared) in [
                    (position, &[5, 6][..], true),
                    (Position::new(3, 26), &[3][..], true),
                    (Position::new(5, 18), &[5, 6][..], false),
                ] {
                    let hits = server
                        .reference_locations(uri.clone(), point, false)
                        .await
                        .unwrap();
                    let mut actual: Vec<_> =
                        hits.iter().map(|h| (&h.uri, h.range.start.line)).collect();
                    let mut expected = Vec::new();
                    for file in [&first, &second] {
                        if file == uri || (shared && case != "different bytes") {
                            expected.extend(lines.iter().map(|line| (file, *line)));
                        }
                    }
                    actual.sort_unstable();
                    expected.sort_unstable();
                    assert_eq!(actual, expected, "{case} {uri} {point:?}");
                }
                let Some(GotoDefinitionResponse::Array(targets)) = server
                    .goto_definition(GotoDefinitionParams {
                        text_document_position_params: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier::new(uri.clone()),
                            position,
                        },
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    })
                    .await
                    .unwrap()
                else {
                    panic!("missing definition for {uri}")
                };
                assert_eq!(targets.len(), 1);
                definitions.push(targets[0].clone());
            }
            assert_ne!(definitions[0].uri, definitions[1].uri);
            assert_eq!(definitions[0].range, definitions[1].range);
        }
    }
}

#[tokio::test]
async fn multi_root_document_packages_follow_the_app_in_both_root_orders() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let a = base.join("A");
    let b = base.join("B");
    let first = ledger_fixture(&a, 50101, "OldFlag", "Boolean");
    let second = ledger_fixture(&b, 50102, "NewFlag", "Integer");
    for roots in [[a.as_path(), b.as_path()], [b.as_path(), a.as_path()]] {
        let service = start_explicit_folders(roots, None).await;
        let server = service.inner();
        for (uri, flag) in [(&second, "NewFlag"), (&first, "OldFlag")] {
            // Assignment completion filters by type. Both flags are Boolean,
            // while SharedValue in the second package is Integer.
            let source = std::fs::read_to_string(uri.to_file_path().unwrap())
                .unwrap()
                .replace("var Entry:", "var Flag: Boolean; Entry:")
                .replace(
                    "    end;",
                    &format!("        Flag := Entry.{flag};\n    end;"),
                );
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), source, 1)
                .unwrap();
        }
        for (uri, flag, other, kind) in [
            (&first, "OldFlag", "NewFlag", "Boolean"),
            (&second, "NewFlag", "OldFlag", "Integer"),
        ] {
            let point = |offset: u32| TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(5, "        Value := Entry.".len() as u32 + offset),
            };
            let Some(CompletionResponse::Array(items)) = server
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier::new(uri.clone()),
                        position: Position::new(6, "        Flag := Entry.".len() as u32),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                })
                .await
                .unwrap()
            else {
                panic!("missing members for {uri}")
            };
            assert!(items.iter().any(|item| item.label == flag));
            assert!(!items.iter().any(|item| item.label == other));
            let hover = server
                .hover(HoverParams {
                    text_document_position_params: point(2),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
                .unwrap();
            let HoverContents::Markup(content) = hover.contents else {
                panic!("expected Markdown")
            };
            assert!(
                content.value.contains(&format!("SharedValue: {kind}")),
                "{}",
                content.value
            );
            let Some(GotoDefinitionResponse::Array(targets)) = server
                .goto_definition(GotoDefinitionParams {
                    text_document_position_params: point(2),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .unwrap()
            else {
                panic!("missing definition for {uri}")
            };
            assert_eq!(targets.len(), 1);
            let target = &targets[0];
            let outline = std::fs::read_to_string(target.uri.to_file_path().unwrap()).unwrap();
            assert!(outline
                .lines()
                .nth(target.range.start.line as usize)
                .unwrap()
                .contains(&format!("SharedValue; {kind}")));
        }
        assert_eq!(
            server.workspace.project.read().await.as_ref().unwrap().root,
            roots[0]
        );
        let loose = Url::from_file_path(base.join("Loose.al")).unwrap();
        assert!(server.document_workspace(&loose).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn open_loose_and_virtual_documents_keep_local_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let a = base.join("A");
    let b = base.join("B");
    ledger_fixture(&a, 50101, "OldFlag", "Boolean");
    ledger_fixture(&b, 50102, "NewFlag", "Integer");
    let loose = base.join("Loose.al");
    let virtual_file = al_symbols::virtual_file::cache_dir().join("LocalProbe.al");
    assert!(al_workspace::is_virtual_package_file(&virtual_file));
    for (first, second) in [(&a, None), (&a, Some(&b)), (&b, Some(&a))] {
        let root = Some(Url::from_directory_path(first).unwrap());
        let service = match second {
            Some(other) => start_explicit_folders([first, other], root).await,
            None => start_explicit_folders([first], root).await,
        };
        let server = service.inner();
        for path in [&loose, &virtual_file] {
            let uri = Url::from_file_path(path).unwrap();
            let text = r#"codeunit 50200 LocalProbe
{
    procedure RunIt()
    var
        LocalValue: Integer;
        Entry: Record "Probe Ledger";
    begin
        LocalValue := 1;
        Consume(LocalValue);
        Entry.SharedValue := 1;
    end;
    local procedure Consume(Amount: Integer) begin end;
}"#;
            server
                .workspace
                .documents
                .open_with_client_version(uri.clone(), text.into(), 1)
                .unwrap();
            let point = |line, column| TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, column),
            };
            let hover = server
                .hover(HoverParams {
                    text_document_position_params: point(7, 10),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
                .unwrap();
            let HoverContents::Markup(content) = hover.contents else {
                panic!("expected Markdown for {uri}")
            };
            assert!(content.value.contains("LocalValue: Integer"), "{uri}");
            let Some(GotoDefinitionResponse::Array(targets)) = server
                .goto_definition(GotoDefinitionParams {
                    text_document_position_params: point(7, 10),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .unwrap()
            else {
                panic!("missing definition for {uri}")
            };
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].uri, uri);
            assert_eq!(targets[0].range.start, Position::new(4, 8));
            let completion = |line, column| {
                server.completion(CompletionParams {
                    text_document_position: point(line, column),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                })
            };
            let Some(CompletionResponse::Array(items)) = completion(7, 11).await.unwrap() else {
                panic!("missing locals for {uri}")
            };
            assert!(items.iter().any(|item| item.label == "LocalValue"), "{uri}");
            let help = server
                .signature_help(SignatureHelpParams {
                    text_document_position_params: point(8, 16),
                    work_done_progress_params: Default::default(),
                    context: None,
                })
                .await
                .unwrap()
                .unwrap();
            assert!(
                help.signatures
                    .iter()
                    .any(|s| s.label.contains("Amount: Integer")),
                "{uri}"
            );
            if path == &loose || second.is_some() {
                let fields = match completion(9, 14).await.unwrap() {
                    Some(CompletionResponse::Array(items)) => items,
                    Some(CompletionResponse::List(list)) => list.items,
                    None => Vec::new(),
                };
                assert!(
                    !fields.iter().any(|item| matches!(
                        item.label.as_str(),
                        "OldFlag" | "NewFlag" | "SharedValue"
                    )),
                    "{uri}"
                );
            }
        }
    }
}

#[tokio::test]
async fn multi_root_document_packages_reuse_then_invalidate_nested_selection() {
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().canonicalize().unwrap();
    let nested = outer.join("Nested");
    let outer_uri = ledger_fixture(&outer, 50101, "OldFlag", "Boolean");
    let uri = ledger_fixture(&nested, 50102, "NewFlag", "Integer");
    let service = start_explicit_folders([&outer, &nested], None).await;
    let server = service.inner();
    let before = server.document_workspace(&uri).await.unwrap().unwrap();
    assert!(Arc::ptr_eq(
        &before.file_index,
        &server.workspace.file_index
    ));
    assert!(!Arc::ptr_eq(&before.symbols, &server.workspace.symbols));
    assert_eq!(
        before.symbols.get_by_name("Probe Ledger")[0].fields[0].name,
        "NewFlag"
    );
    server.workspace.mark_generation_changed();
    let warm = server.document_workspace(&uri).await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&before.symbols, &warm.symbols));
    let package = nested.join(".alpackages/Ledgers.app");
    std::fs::remove_file(&package).unwrap();
    let removed = server.document_workspace(&uri).await.unwrap().unwrap();
    assert!(removed.symbols.get_by_name("Probe Ledger").is_empty());
    // Both apps now select exactly the same file. Reuse its index while
    // retaining the nested caller's own project context.
    server.workspace.config.write().await.package_cache_path = Some(outer.join(".alpackages"));
    let shared = server.document_workspace(&uri).await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&shared.symbols, &server.workspace.symbols));
    assert_eq!(shared.project.read().await.as_ref().unwrap().root, nested);
    let text = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text, 1)
        .unwrap();
    let hits = server
        .reference_locations(uri.clone(), Position::new(5, 24), false)
        .await
        .unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(hits.iter().any(|hit| hit.uri == outer_uri));
    assert!(hits.iter().any(|hit| hit.uri == uri));
    let manifest = nested.join("app.json");
    let mut app: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    app["dependencies"][0]["version"] = "2.0.0.0".into();
    std::fs::write(&manifest, app.to_string()).unwrap();
    let changed = server.document_workspace(&uri).await.unwrap().unwrap();
    assert!(changed.symbols.get_by_name("Probe Ledger").is_empty());
    assert_eq!(
        server.workspace.symbols.get_by_name("Probe Ledger")[0].fields[0].name,
        "OldFlag"
    );
}
