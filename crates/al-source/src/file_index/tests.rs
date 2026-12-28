use super::*;
use std::fs;

#[test]
fn an_action_never_claims_the_same_named_procedure_in_the_file_index() {
    let index = FileIndex::new();
    let path = PathBuf::from("Dispatch.Page.al");
    // The first two versions show a page while its actions block is being
    // typed. Keep the real procedure's target even if the action is direct.
    for actions in [
        "action(Post) { }",
        "action(Draft) action(Post) { trigger OnAction() begin end; }",
        "actions { area(Processing) { action(Post) { trigger OnAction() begin end; } } }",
    ] {
        let page = format!("page 50100 Dispatch {{ {actions} procedure Post() begin end; }}");
        let start = page.find("Post()").unwrap() as u32;
        index.add_file(path.clone(), page);
        let hits = index.lookup_procedures("Post").unwrap();
        assert_eq!(hits.len(), 1, "{actions}: {hits:?}");
        assert_eq!(hits[0].file, path);
        assert_eq!(hits[0].selection_range.start.character, start, "{actions}");
        assert_eq!(
            hits[0].selection_range.end.character,
            start + 4,
            "{actions}"
        );
        assert!(index.lookup_procedures("Draft").is_none(), "{actions}");
        assert!(index.lookup_procedures("OnAction").is_none(), "{actions}");
        index.add_file(path.clone(), format!("page 50100 Dispatch {{ {actions} }}"));
        assert!(index.lookup_procedures("Post").is_none(), "{actions}");
    }
}

#[test]
fn editor_index_tracks_nested_scopes_and_overloads_through_typing_and_recovery() {
    use al_syntax::{extract_document_symbols, AlParser};
    let index = FileIndex::new();
    let path = PathBuf::from("Sales.Codeunit.al");
    let source = "codeunit 50100 Sales\r\n{\r\n\
        procedure Check(Flag: Boolean)\r\n\
        begin\r\n    if Flag then Message('After');\r\nend;\r\n\
        procedure Check(Count: Integer) begin if Count > 0 then exit; end;\r\n\
        trigger OnRun() begin Check(true); end;\r\n}\r\n\
        codeunit 50101 Other { procedure Check(Amount: Decimal) begin end; }";
    let symbols: &[String] = &[];
    let mut old = source.to_owned();
    index.add_file(path.clone(), old.clone());
    let saved = index.cached_symbol_entry(&path).unwrap();
    for (from, to) in [
        ("if Flag", "if Ready"),
        ("'After'", "'Après 🎯'"),
        ("Check(Count", "Recheck(Count"),
        ("then exit", "then begin\r\n exit"),
        ("then begin\r\n exit", "then exit"),
        ("Recheck(Count", "Check(Count"),
        ("if Ready", "if Flag"),
        ("'Après 🎯'", "'After'"),
    ] {
        let next = old.replacen(from, to, 1);
        let previous = index.cached_parse_entry(&path).unwrap();
        let tree =
            AlParser::parse_editor_tree(&next, symbols, Some((&previous.0, previous.1.clone())));
        index.add_file_with_tree(path.clone(), next.clone(), tree);
        let fresh = AlParser::parse_editor_tree(&next, symbols, None);
        let expected = extract_document_symbols(&fresh, &next);
        let actual = index.cached_symbol_entry(&path).unwrap();
        assert_eq!(actual.as_ref(), &expected, "{next}");
        let calls: Vec<_> = expected
            .iter()
            .flat_map(|obj| obj.children.iter().flatten())
            .filter(|s| s.name == "Check")
            .map(|s| s.selection_range)
            .collect();
        let indexed: Vec<_> = index
            .lookup_procedures("Check")
            .unwrap()
            .into_iter()
            .map(|entry| entry.selection_range)
            .collect();
        assert_eq!(calls, indexed);
        old = next;
    }
    assert_eq!(old, source);
    assert_eq!(index.cached_symbol_entry(&path).unwrap(), saved);
}

#[test]
fn cached_source_trees_report_the_same_syntax_errors_on_demand() {
    use al_syntax::AlParser;
    let source = "StrayText\r\ncodeunit 50100 Sample { procedure Test() begin end; }";
    let path = PathBuf::from("/ws/Sample.al");
    let index = FileIndex::new();
    let expected = AlParser::parse_quick(source);
    assert!(!expected.errors.is_empty());
    let check = || {
        let (indexed, tree) = index.get_cached_parse(&path).unwrap();
        let errors = AlParser::errors_from_tree(&tree, indexed.as_bytes());
        assert_eq!(errors.len(), expected.errors.len());
        for (actual, expected) in errors.iter().zip(&expected.errors) {
            assert_eq!(actual.message, expected.message);
            assert_eq!(actual.code, expected.code);
            assert_eq!(actual.range, expected.range);
        }
    };
    index.add_file(path.clone(), source.into());
    check();
    index.add_staged(index.stage_source(
        path.clone(),
        SourceText::decode(source.as_bytes().to_vec()).unwrap(),
        None,
    ));
    check();
}

#[test]
fn symbol_readers_share_a_snapshot_until_the_file_is_reindexed() {
    let index = FileIndex::new();
    let path = PathBuf::from("/ws/Posting.al");
    let source = "codeunit 50100 Posting { procedure Original() begin end; }";
    index.add_file(path.clone(), source.into());
    let original = index.cached_symbol_entry(&path).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &original,
        &index.cached_symbol_entry(&path).unwrap()
    ));

    index.add_file(path.clone(), source.replace("Original", "Updated"));
    let updated = index.cached_symbol_entry(&path).unwrap();
    assert!(!std::sync::Arc::ptr_eq(&original, &updated));
    index.remove_file(&path);
    assert!(index.cached_symbol_entry(&path).is_none());
    assert_eq!(original[0].children.as_ref().unwrap()[0].name, "Original");
    assert_eq!(updated[0].children.as_ref().unwrap()[0].name, "Updated");
}

/// A daemon refresh re-indexes a changed file while requests on other
/// connections read the index. Removing the file's entries before
/// re-adding them let such a request find the object missing.
#[test]
fn re_indexing_a_file_never_hides_its_object_or_procedures() {
    let index = std::sync::Arc::new(FileIndex::new());
    let path = PathBuf::from("/ws/Mgt.Codeunit.al");
    let text = |n: usize| {
        format!(
            "codeunit 50100 Mgt\n{{\n    procedure Run()\n    begin\n        Message('{n}');\n    end;\n}}\n"
        )
    };
    index.add_file(path.clone(), text(0));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let (index, done) = (index.clone(), done.clone());
        std::thread::spawn(move || {
            let mut misses = 0;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                if index.object_path("mgt").is_none() {
                    misses += 1;
                }
                if index
                    .procedures
                    .get("run")
                    .is_none_or(|entries| entries.is_empty())
                {
                    misses += 1;
                }
            }
            misses
        })
    };
    for n in 1..2000 {
        index.add_file(path.clone(), text(n));
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        reader.join().unwrap(),
        0,
        "a reader saw the object or procedure missing"
    );
}

#[test]
fn re_indexing_drops_what_the_file_no_longer_declares() {
    let index = FileIndex::new();
    let path = PathBuf::from("/ws/Obj.al");
    index.add_file(
        path.clone(),
        "table 50100 Old\n{\n}\ncodeunit 50101 Keep\n{\n    procedure Gone()\n    begin\n    end;\n    procedure Stays()\n    begin\n    end;\n}\n"
            .to_string(),
    );
    index.add_file(
        path.clone(),
        "page 50100 Old\n{\n}\ncodeunit 50101 Keep\n{\n    procedure Stays()\n    begin\n    end;\n}\n"
            .to_string(),
    );
    assert_eq!(index.object_path_of_kind("Old", &["table"]), None);
    assert_eq!(
        index.object_path_of_kind("Old", &["page"]),
        Some(path.clone())
    );
    assert_eq!(index.object_path("Keep"), Some(path.clone()));
    assert!(index.procedures.get("gone").is_none());
    assert_eq!(index.procedures.get("stays").map(|e| e.len()), Some(1));
    assert_eq!(index.procedures_snapshot(&path), vec!["stays".to_string()]);
}

#[test]
fn new_files_with_a_common_procedure_do_not_scan_previous_owners() {
    let index = FileIndex::new();
    let owners = 256;
    for id in 0..owners {
        index.add_file(
            PathBuf::from(format!("/ws/C{id}.al")),
            format!(
                "codeunit {} C{id} {{ procedure Run() begin end; procedure Run(N: Integer) begin end; }}",
                50100 + id
            ),
        );
    }
    assert_eq!(index.lookup_procedures("run").unwrap().len(), owners * 2);
    let checks = || {
        index
            .procedure_owner_checks
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    assert_eq!(checks(), 0, "new files cannot already own a declaration");

    let path = PathBuf::from("/ws/C0.al");
    let one = "codeunit 50100 C0 { procedure Run() begin end; }";
    index.add_file(path.clone(), one.into());
    let after_edit = checks();
    assert!(after_edit <= owners * 2);
    assert_eq!(
        index.lookup_procedures("run").unwrap().len(),
        owners * 2 - 1
    );
    index.add_file(path.clone(), "codeunit 50100 C0 { }".into());
    assert!(index.procedures_snapshot(&path).is_empty());
    assert_eq!(
        index.lookup_procedures("run").unwrap().len(),
        owners * 2 - 2
    );
    index.add_file(path.clone(), one.into());
    assert_eq!(checks(), after_edit);
    let entries = index.lookup_procedures("run").unwrap();
    assert_eq!(entries.iter().filter(|p| p.file == path).count(), 1);
    assert_eq!(entries.len(), owners * 2 - 1);
}

#[test]
fn simultaneous_first_publications_do_not_duplicate_procedure_owners() {
    let index = FileIndex::new();
    let writers = 8;
    let start = std::sync::Barrier::new(writers);
    let path = PathBuf::from("/ws/Shared.al");
    std::thread::scope(|scope| {
        for _ in 0..writers {
            scope.spawn(|| {
                start.wait();
                index.add_file(path.clone(),
                    "codeunit 50100 Shared { procedure Post() begin end; procedure Post(N: Integer) begin end; }".into());
            });
        }
    });
    assert_eq!(index.procedures_snapshot(&path), ["post"]);
    assert_eq!(index.lookup_procedures("post").unwrap().len(), 2);
    index.remove_file(&path);
    assert!(index.lookup_procedures("post").is_none());
}

#[test]
fn reindex_keeps_overloads_in_source_order_and_preserves_other_owners() {
    let index = FileIndex::new();
    let path = PathBuf::from("/ws/Sales.al");
    let other = PathBuf::from("/ws/Purchase.al");
    index.add_file(
        other.clone(),
        "codeunit 50101 Purchase { procedure Post() begin end; }".into(),
    );
    let source = "codeunit 50100 Sales
{
    procedure ValidateOrder() begin end;
    procedure Post() begin end;
    procedure Preview() begin end;
    procedure Post(Amount: Integer) begin end;
}";
    // A second publication must replace the overloads, including their
    // selection ranges, rather than appending them to the previous list.
    for offset in [0, 1] {
        index.add_file(path.clone(), format!("{}{source}", "\n".repeat(offset)));
        assert_eq!(
            index.procedures_snapshot(&path),
            ["validateorder", "post", "preview"]
        );
        let posts = index.lookup_procedures("POST").unwrap();
        assert_eq!(posts.len(), 3);
        assert_eq!(posts.iter().filter(|p| p.file == other).count(), 1);
        let lines: Vec<_> = posts
            .iter()
            .filter(|p| p.file == path)
            .map(|p| p.selection_range.start.line as usize)
            .collect();
        assert_eq!(lines, [3 + offset, 5 + offset]);
    }

    index.add_file(path.clone(), "codeunit 50100 Sales {}".into());
    assert!(index.procedures_snapshot(&path).is_empty());
    assert!(index.lookup_procedures("Preview").is_none());
    let remaining = index.lookup_procedures("Post").unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].file, other);
    index.remove_file(&other);
    assert!(index.lookup_procedures("Post").is_none());
}

/// A same-length rewrite that keeps the mtime (a coarse filesystem clock,
/// or two writes inside one tick) must still be picked up.
#[test]
fn a_same_size_rewrite_within_the_same_mtime_is_picked_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Racy.Codeunit.al");
    let write = |text: &str, modified: SystemTime| {
        fs::write(&path, text).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    };
    let tick = SystemTime::now();
    let index = FileIndex::new();
    write("codeunit 50100 \"Written Later\" { }", tick);
    index.incremental_scan(dir.path()).unwrap();

    write("codeunit 50100 \"Renamed Later\" { }", tick);
    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(delta.changed, vec![path.clone()]);
    assert!(index.files.get(&path).unwrap().contains("Renamed Later"));
}

/// An old file is trusted on its metadata and not re-read every scan.
#[test]
fn a_file_older_than_the_racy_window_is_not_reread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Settled.Codeunit.al");
    fs::write(&path, "codeunit 50100 Settled { }").unwrap();
    let old = SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let index = FileIndex::new();
    index.incremental_scan(dir.path()).unwrap();

    assert!(!index.racy.contains(&path));
    assert!(index.incremental_scan(dir.path()).unwrap().is_empty());
}

#[test]
fn a_single_path_is_scanned_exactly_when_the_walk_would_index_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for relative in [
        "src/Kept.al",
        ".hidden/Skipped.al",
        "node_modules/pkg/Skipped.al",
        ".alpackages/Skipped.al",
        "src/Notes.txt",
    ] {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "codeunit 50100 X { }").unwrap();
    }
    let walked = collect_al_files(root).unwrap();
    assert_eq!(walked, vec![root.join("src/Kept.al")]);

    assert!(is_scanned_path(root, &root.join("src/Kept.al")));
    assert!(is_scanned_path(root, &root.join("src/Deleted.al")));
    assert!(!is_scanned_path(root, &root.join(".hidden/Skipped.al")));
    assert!(!is_scanned_path(
        root,
        &root.join("node_modules/pkg/Skipped.al")
    ));
    assert!(!is_scanned_path(root, &root.join(".alpackages/Skipped.al")));
    assert!(!is_scanned_path(root, &root.join("src/Notes.txt")));
    assert!(!is_scanned_path(root, &root.join("../Outside.al")));
    assert!(!is_scanned_path(&root.join("src"), &root.join("Other.al")));
}

#[cfg(unix)]
#[test]
fn a_path_through_a_symlinked_directory_is_not_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("Linked.al"), "codeunit 50100 X { }").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();

    assert!(collect_al_files(dir.path()).unwrap().is_empty());
    assert!(!is_scanned_path(
        dir.path(),
        &dir.path().join("linked/Linked.al")
    ));
}

fn setup_test_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();

    let al_content = r#"table 50100 "My Test Table"
{
fields
{
    field(1; "Code"; Code[20]) { }
}
}
"#;
    fs::write(dir.path().join("MyTestTable.al"), al_content).unwrap();

    let page_content = r#"page 50100 "My Test Page"
{
SourceTable = "My Test Table";
}
"#;
    fs::write(dir.path().join("MyTestPage.al"), page_content).unwrap();

    fs::write(dir.path().join("readme.md"), "# Hello").unwrap();

    let sub_dir = dir.path().join("src");
    fs::create_dir(&sub_dir).unwrap();
    let codeunit_content = r#"codeunit 50100 "My Codeunit"
{
procedure DoSomething()
begin
end;
}
"#;
    fs::write(sub_dir.join("MyCodeunit.al"), codeunit_content).unwrap();

    let hidden = dir.path().join(".hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("Secret.al"), "table 1 Secret {}").unwrap();

    let packages = dir.path().join(".alpackages");
    fs::create_dir(&packages).unwrap();
    fs::write(packages.join("Dep.al"), "table 2 Dep {}").unwrap();

    dir
}

#[test]
fn scan_finds_al_files() {
    let dir = setup_test_dir();
    let index = FileIndex::new();
    let count = index.scan(dir.path()).unwrap();

    assert_eq!(
        count, 3,
        "Should find 3 .al files (2 root + 1 subdirectory)"
    );
    assert_eq!(index.len(), 3);
}

#[test]
fn bounded_parallel_scan_preserves_symbols_encodings_and_duplicate_owners() {
    let root = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for (app, symbols) in [("app", r#"["NEXT"]"#), ("test", "[]")] {
        let dir = root.path().join(app);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("app.json"),
            format!(r#"{{"name":"{app}","preprocessorSymbols":{symbols}}}"#),
        )
        .unwrap();
        // Cross more than one batch so the same name is owned in both.
        for i in 0..37 {
            let path = dir.join(format!("{i:02}.al"));
            let text = format!(
                "codeunit {} Owner{i}\n{{\n#if NEXT\n    procedure NextApi()\n#else\n    procedure OldApi()\n#endif\n    begin\n    end;\n}}\n",
                50100 + i
            );
            if i == 0 {
                fs::write(&path, utf16(&text, app == "test")).unwrap();
            } else {
                fs::write(&path, text).unwrap();
            }
            files.push(path);
        }
    }
    fs::write(root.path().join("broken.al"), [0xff, 0x00, 0xff]).unwrap();
    let serial = FileIndex::new();
    let pooled = FileIndex::new();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let (expected, skipped) = serial.scan_reporting(root.path()).unwrap();
    let (actual, gaps) = pooled.scan_reporting_in(root.path(), Some(&pool)).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(skipped, gaps);
    assert_eq!(gaps.len(), 1);
    assert_eq!(actual, files.len() + gaps.len());
    assert_eq!(pooled.len(), files.len());
    for path in &files {
        assert_eq!(serial.get_content(path), pooled.get_content(path));
        assert_eq!(serial.is_utf16(path), pooled.is_utf16(path));
        let name = &serial.object_infos_in(path)[0].name;
        assert_eq!(&pooled.object_infos_in(path)[0].name, name);
        assert_eq!(pooled.object_paths(name).len(), 2);
        assert_eq!(serial.object_paths(name), pooled.object_paths(name));
        assert_eq!(
            serial.procedures_snapshot(path),
            pooled.procedures_snapshot(path)
        );
    }
    assert_eq!(pooled.procedures_snapshot(&files[0]), ["nextapi"]);
    assert_eq!(pooled.procedures_snapshot(&files[37]), ["oldapi"]);
    assert!(pooled.incremental_scan(root.path()).unwrap().is_empty());
}

#[test]
fn strict_file_metadata_enforces_limits_and_missing_files() {
    let dir = tempfile::tempdir().unwrap();

    let small = dir.path().join("small.al");
    fs::write(&small, "codeunit 1 X {}").unwrap();
    assert!(strict_file_metadata(&small).unwrap().size < MAX_AL_FILE_BYTES);

    assert!(matches!(
        strict_file_metadata(&dir.path().join("missing.al")),
        Err(ScanError::InspectPath { .. })
    ));

    // A file just over the cap is rejected. Use a sparse file via set_len
    // so the test stays cheap.
    let big = dir.path().join("big.al");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(MAX_AL_FILE_BYTES + 1).unwrap();
    drop(f);
    assert!(matches!(
        strict_file_metadata(&big),
        Err(ScanError::FileTooLarge { .. })
    ));
}

#[test]
fn read_source_file_distinguishes_regular_missing_and_oversized_sources() {
    let dir = tempfile::tempdir().unwrap();

    let regular = dir.path().join("Regular.al");
    fs::write(&regular, "codeunit 50100 Regular {}").unwrap();
    assert_eq!(
        read_source_file(&regular).unwrap().as_deref(),
        Some("codeunit 50100 Regular {}")
    );

    assert_eq!(
        read_source_file(&dir.path().join("Missing.al")).unwrap(),
        None
    );

    let oversized = dir.path().join("Oversized.al");
    let file = std::fs::File::create(&oversized).unwrap();
    file.set_len(MAX_AL_FILE_BYTES + 1).unwrap();
    drop(file);
    assert!(matches!(
        read_source_file(&oversized),
        Err(ScanError::FileTooLarge { .. })
    ));
}

#[cfg(unix)]
#[test]
fn read_source_file_rejects_symlinks_and_directories() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("Source.al");
    fs::write(&source, "codeunit 50100 Source {}").unwrap();

    let link = dir.path().join("Linked.al");
    symlink(&source, &link).unwrap();
    assert!(matches!(
        read_source_file(&link),
        Err(ScanError::NotRegularFile { .. })
    ));
    assert!(matches!(
        read_source_file(dir.path()),
        Err(ScanError::NotRegularFile { .. })
    ));
}

#[test]
fn scan_skips_oversized_al_file_and_indexes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ok.al"), "codeunit 1 Ok {}").unwrap();
    let big = dir.path().join("big.al");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(MAX_AL_FILE_BYTES + 1).unwrap();
    drop(f);

    let index = FileIndex::new();
    let (found, skipped) = index
        .scan_reporting(dir.path())
        .expect("an oversized source is skipped, not fatal");
    assert_eq!(found, 2, "the skipped file is still one of the files found");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].path, big);
    assert!(index.get_content(&dir.path().join("ok.al")).is_some());
    assert!(index.get_content(&big).is_none());
    assert_eq!(index.len(), 1);
}

#[test]
fn scan_skips_invalid_utf8_and_keeps_the_other_files() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("Existing.al");
    fs::write(&existing, "codeunit 1 Existing {}").unwrap();
    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();

    let invalid = dir.path().join("Invalid.al");
    fs::write(&invalid, [0xff, 0xff]).unwrap();
    let (_, skipped) = index
        .scan_reporting(dir.path())
        .expect("non-UTF-8 AL source is skipped, not fatal");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].path, invalid);
    assert!(index.get_content(&existing).is_some());
    assert!(index.get_content(&invalid).is_none());
    assert_eq!(index.len(), 1);
}

#[test]
fn scan_skips_unreadable_file() {
    let dir = tempfile::tempdir().unwrap();
    let valid = dir.path().join("Valid.al");
    fs::write(&valid, "codeunit 1 Valid {}").unwrap();
    let invalid = dir.path().join("Invalid.al");
    fs::write(&invalid, [0xff, 0xff]).unwrap();

    let index = FileIndex::new();
    let (found, skipped) = index
        .scan_reporting(dir.path())
        .expect("an unreadable file is skipped, not fatal");
    assert_eq!(found, 2);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].path, invalid);
    assert!(!skipped[0].message.is_empty(), "the skip carries a reason");
    assert!(index.get_content(&valid).is_some());
    assert!(index.get_content(&invalid).is_none());
}

#[test]
fn scan_has_no_arbitrary_directory_depth_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let mut nested = dir.path().to_path_buf();
    for index in 0..24 {
        nested.push(format!("level-{index:02}"));
    }
    fs::create_dir_all(&nested).unwrap();
    let deep = nested.join("Deep.al");
    fs::write(&deep, "codeunit 1 Deep {}").unwrap();

    let index = FileIndex::new();
    assert_eq!(index.scan(dir.path()).unwrap(), 1);
    assert!(index.get_content(&deep).is_some());
}

#[cfg(unix)]
#[test]
fn scan_does_not_follow_file_or_directory_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("Outside.al");
    fs::write(&outside_file, "codeunit 1 Outside {}").unwrap();
    symlink(&outside_file, dir.path().join("FileLink.al")).unwrap();
    symlink(outside.path(), dir.path().join("DirectoryLink")).unwrap();
    fs::write(dir.path().join("Inside.al"), "codeunit 2 Inside {}").unwrap();

    let index = FileIndex::new();
    assert_eq!(index.scan(dir.path()).unwrap(), 1);
    assert!(index.find_by_object_name("Inside").is_some());
    assert!(index.find_by_object_name("Outside").is_none());
}

#[cfg(unix)]
#[test]
fn discovery_preserves_an_aliased_project_root() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().unwrap();
    let project = parent.path().join("project");
    let alias = parent.path().join("alias");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("Inside.al"), "codeunit 2 Inside {}").unwrap();
    symlink(&project, &alias).unwrap();

    assert_eq!(
        collect_al_files(&alias).unwrap(),
        vec![alias.join("Inside.al")],
        "discovery paths must use the same root identity as the index caller"
    );
}

#[test]
fn incremental_scan_skips_file_that_grew_oversized_and_drops_its_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Grower.al");
    fs::write(&path, "codeunit 50100 \"Grower\" { }").unwrap();

    let index = FileIndex::new();
    let first = index.incremental_scan(dir.path()).unwrap();
    assert_eq!(first.changed.len(), 1, "small file indexed on first scan");
    assert!(index.get_content(&path).is_some());
    assert_eq!(index.len(), 1);

    // Grow the file past the cap (sparse) so the next scan must skip it.
    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(MAX_AL_FILE_BYTES + 1).unwrap();
    drop(f);

    let second = index
        .incremental_scan(dir.path())
        .expect("an oversized changed file is skipped, not fatal");
    assert_eq!(second.skipped.len(), 1);
    assert_eq!(second.skipped[0].path, path);
    assert!(
        second.changed.contains(&path),
        "the dropped entries are reported as changed"
    );
    assert!(
        second.topology_changed,
        "the dropped object leaves the topology"
    );
    assert!(index.get_content(&path).is_none());
    assert_eq!(index.len(), 0);

    // Shrink the file back under the cap. The next refresh retries it.
    fs::write(&path, "codeunit 50100 \"Grower\" { }").unwrap();
    let third = index.incremental_scan(dir.path()).unwrap();
    assert!(third.skipped.is_empty());
    assert!(third.changed.contains(&path));
    assert!(index.get_content(&path).is_some());
}

fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    std::iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(|unit| {
            if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            }
        })
        .collect()
}

/// Each way a file can be missing is recorded with its reason, for a new index
/// and for one that held the file, and is gone after the file is repaired or
/// deleted, with no new index.
#[test]
fn gaps_name_the_missing_file_and_clear_when_it_is_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("A.Codeunit.al");
    let good = "codeunit 50100 A { }";
    let not_text = [good.as_bytes(), &[0xff]].concat();
    let warm = FileIndex::new();
    fs::write(&file, good).unwrap();
    warm.incremental_scan(dir.path()).unwrap();
    assert!(warm.is_complete());

    let oversized = || {
        fs::File::create(&file)
            .unwrap()
            .set_len(MAX_AL_FILE_BYTES + 1)
            .unwrap();
    };
    let invalid = || fs::write(&file, &not_text).unwrap();
    let breakages: [(&dyn Fn(), GapReason); 2] = [
        (&oversized, GapReason::TooLarge),
        (&invalid, GapReason::NotText),
    ];
    for (break_it, reason) in breakages {
        break_it();
        let cold = FileIndex::new();
        cold.scan(dir.path()).unwrap();
        warm.incremental_scan(dir.path()).unwrap();
        for index in [&cold, &warm] {
            let gaps = index.gaps();
            assert_eq!(gaps.len(), 1);
            assert_eq!((&gaps[0].path, gaps[0].reason), (&file, reason));
            assert!(gaps[0].message.contains("A.Codeunit.al"));
            assert!(!index.is_complete());
        }
        // The gap survives a scan that finds nothing new.
        warm.incremental_scan(dir.path()).unwrap();
        assert!(!warm.is_complete());

        fs::write(&file, good).unwrap();
        for index in [&cold, &warm] {
            index.incremental_scan(dir.path()).unwrap();
            assert!(index.is_complete());
            assert_eq!(index.get_content(&file).as_deref(), Some(good));
        }
    }

    fs::write(&file, &not_text).unwrap();
    warm.incremental_scan(dir.path()).unwrap();
    assert!(!warm.is_complete());
    fs::remove_file(&file).unwrap();
    warm.incremental_scan(dir.path()).unwrap();
    assert!(warm.is_complete(), "a deleted file is not missing");
}

/// The Microsoft compiler reads UTF-16 with a byte order mark, so the index
/// does as well. The edit paths write UTF-8, so their reader refuses it.
#[test]
fn utf16_source_is_indexed_and_refused_for_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("A.Codeunit.al");
    let text = "codeunit 50100 \"Größe 😀\"\r\n{\r\n}\r\n";
    let index = FileIndex::new();
    for big_endian in [false, true] {
        fs::write(&file, utf16(text, big_endian)).unwrap();
        index.incremental_scan(dir.path()).unwrap();
        assert!(index.is_complete());
        assert_eq!(index.get_content(&file).as_deref(), Some(text));
        assert_eq!(index.object_infos_in(&file)[0].name, "Größe 😀");
        assert!(index.is_utf16(&file));
        assert!(index.holds_text(&file, text));
        assert!(!index.holds_text(&file, text.trim_end()));
        let utf8 = SourceText::decode(text.as_bytes().to_vec()).unwrap();
        assert!(!index.holds_source(&file, &utf8));
        let error = read_source_file(&file).unwrap_err();
        assert!(error.to_string().contains("save it as UTF-8"), "{error}");
    }
    fs::write(&file, text).unwrap();
    index.incremental_scan(dir.path()).unwrap();
    assert!(!index.is_utf16(&file));
    assert_eq!(read_source_file(&file).unwrap().as_deref(), Some(text));

    let whole = utf16(text, false);
    let odd = &whole[..whole.len() - 1];
    let lone_surrogate = [0xff, 0xfe, 0x00, 0xd8];
    let utf32 = [0xff, 0xfe, 0, 0, b'c', 0, 0, 0];
    for bytes in [odd, &lone_surrogate, &utf32] {
        assert_eq!(SourceText::decode(bytes.to_vec()), None);
    }
}

#[test]
fn multi_root_byte_limit_rejects_the_whole_scan_before_reading_sources() {
    let dir = tempfile::tempdir().unwrap();
    let roots = [dir.path().join("A"), dir.path().join("B")];
    for root in &roots {
        fs::create_dir(root).unwrap();
    }
    let index = FileIndex::new();
    let saved = roots[0].join("Saved.al");
    let text = "codeunit 50100 Saved { }";
    fs::write(&saved, text).unwrap();
    index.scan_folders_in(&roots, None).unwrap();

    // Sparse files exercise the metadata preflight without allocating the
    // workspace budget. Each folder fits separately.
    for i in 0..=MAX_WORKSPACE_SOURCE_BYTES / MAX_AL_FILE_BYTES {
        fs::File::create(roots[(i % 2) as usize].join(format!("{i}.al")))
            .unwrap()
            .set_len(MAX_AL_FILE_BYTES)
            .unwrap();
    }
    assert!(matches!(
        index.scan_folders_in(&roots, None),
        Err(ScanError::WorkspaceTooLarge { .. })
    ));
    assert_eq!(index.len(), 1);
    assert!(index.holds_text(&saved, text));
}

/// Past the file limit the index keeps the last complete scan and says it is
/// incomplete. Back under the limit the next scan clears that.
#[test]
fn crossing_the_file_limit_is_recorded_in_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    for number in 0..MAX_WORKSPACE_FILES {
        fs::write(dir.path().join(format!("{number}.al")), "").unwrap();
    }
    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();
    assert!(index.is_complete());

    let extra = dir.path().join("Extra.al");
    fs::write(&extra, "codeunit 60100 Extra { }").unwrap();
    for _ in 0..2 {
        assert!(index.incremental_scan(dir.path()).is_err());
        let gaps = index.gaps();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].reason, GapReason::FileLimit);
        assert_eq!(gaps[0].path, dir.path());
        assert!(gaps[0].message.contains("folder of one app"));
        assert!(!gaps[0].message.contains("increase"));
        assert_eq!(index.len(), MAX_WORKSPACE_FILES);
    }
    let cold = FileIndex::new();
    assert!(cold.scan(dir.path()).is_err());
    assert_eq!(cold.gaps()[0].reason, GapReason::FileLimit);

    fs::remove_file(&extra).unwrap();
    for index in [&index, &cold] {
        index.incremental_scan(dir.path()).unwrap();
        assert!(index.is_complete());
        assert_eq!(index.len(), MAX_WORKSPACE_FILES);
    }
}

/// A save that overlaps one read is read again in the same scan, so it leaves
/// no gap. A file that changes on every read is recorded and keeps its text.
#[test]
fn a_save_during_the_read_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("A.Codeunit.al");
    fs::write(&file, "codeunit 50100 A { }").unwrap();
    let index = FileIndex::new();
    index.incremental_scan(dir.path()).unwrap();

    fs::write(&file, "codeunit 50101 Before { }").unwrap();
    let reads = std::cell::Cell::new(0);
    let saving_until = |last: usize| {
        let (file, reads) = (&file, &reads);
        move |path: &Path, metadata: &FileMetadata| {
            read_stable_file_with(path, metadata, |path| {
                let bytes = fs::read(path);
                reads.set(reads.get() + 1);
                if reads.get() <= last {
                    let padding = " ".repeat(reads.get());
                    fs::write(file, format!("codeunit 50102 After {{ }}{padding}")).unwrap();
                }
                bytes
            })
        }
    };
    let delta = index
        .incremental_scan_with(dir.path(), saving_until(1))
        .unwrap();
    assert!(delta.skipped.is_empty());
    assert!(index.is_complete());
    assert_eq!(index.object_infos_in(&file)[0].id, Some(50102));

    reads.set(0);
    index
        .incremental_scan_with(dir.path(), saving_until(usize::MAX))
        .unwrap();
    assert_eq!(index.gaps()[0].reason, GapReason::ChangedWhileRead);
    assert_eq!(index.object_infos_in(&file)[0].id, Some(50102));
    let last_settled = index.get_content(&file).unwrap();
    assert!(!index.holds_text(&file, &last_settled));

    index.incremental_scan(dir.path()).unwrap();
    assert!(index.is_complete());
}

#[test]
fn incremental_scan_skips_invalid_utf8_and_indexes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let valid = dir.path().join("a.al");
    fs::write(&valid, "codeunit 1 Old {}").unwrap();
    let index = FileIndex::new();
    index.incremental_scan(dir.path()).unwrap();

    // In one refresh: a.al changes and b.al is not valid UTF-8.
    fs::write(&valid, "codeunit 1 New {}").unwrap();
    let invalid = dir.path().join("b.al");
    fs::write(&invalid, [0xff, 0xff]).unwrap();
    let delta = index
        .incremental_scan(dir.path())
        .expect("a non-UTF-8 file is skipped, not fatal");

    assert_eq!(delta.skipped.len(), 1);
    assert_eq!(delta.skipped[0].path, invalid);
    assert!(
        !delta.skipped[0].message.is_empty(),
        "the skip carries a reason"
    );
    assert!(delta.changed.contains(&valid));
    assert_eq!(
        index.get_content(&valid).as_deref(),
        Some("codeunit 1 New {}")
    );
    assert!(index.get_content(&invalid).is_none());
    assert_eq!(index.len(), 1);
}

#[test]
fn scan_skips_hidden_and_alpackages() {
    let dir = setup_test_dir();
    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();

    assert!(index.find_by_object_name("secret").is_none());
    assert!(index.find_by_object_name("dep").is_none());
}

#[test]
fn scan_indexes_object_names() {
    let dir = setup_test_dir();
    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();

    assert!(index.find_by_object_name("my test table").is_some());
    assert!(index.find_by_object_name("My Test Table").is_some());
    assert!(index.find_by_object_name("MY TEST TABLE").is_some());
    assert!(index.find_by_object_name("my test page").is_some());
    assert!(index.find_by_object_name("my codeunit").is_some());
}

#[test]
fn get_content_returns_file_text() {
    let dir = setup_test_dir();
    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();

    let table_path = dir.path().join("MyTestTable.al");
    let content = index.get_content(&table_path);
    assert!(content.is_some());
    assert!(content.unwrap().contains("My Test Table"));
}

#[test]
fn add_file_indexes_content_and_object() {
    let index = FileIndex::new();
    let path = PathBuf::from("/tmp/test/NewTable.al");
    let content = r#"table 50200 "Added Table" { }"#.to_string();

    index.add_file(path.clone(), content);

    assert_eq!(index.len(), 1);
    assert!(index.find_by_object_name("added table").is_some());
    assert!(index.get_content(&path).is_some());
}

#[test]
fn remove_file_cleans_all_maps() {
    let index = FileIndex::new();
    let path = PathBuf::from("/tmp/test/RemoveMe.al");
    let content = r#"page 50300 "Remove Me" { }"#.to_string();

    index.add_file(path.clone(), content);
    assert_eq!(index.len(), 1);
    assert!(index.find_by_object_name("remove me").is_some());

    index.remove_file(&path);
    assert_eq!(index.len(), 0);
    assert!(index.find_by_object_name("remove me").is_none());
    assert!(index.get_content(&path).is_none());
}

#[test]
fn remove_file_preserves_other_owners_object_mapping() {
    let index = FileIndex::new();
    let table_path = PathBuf::from("/tmp/test/TableFoo.al");
    let page_path = PathBuf::from("/tmp/test/PageFoo.al");

    index.add_file(
        table_path.clone(),
        r#"table 50100 "Foo" { fields { } }"#.to_string(),
    );
    index.add_file(
        page_path.clone(),
        r#"page 50100 "Foo" { layout { } actions { } }"#.to_string(),
    );
    assert_eq!(index.object_count(), 2);

    index.remove_file(&table_path);

    let resolved = index.find_by_object_name("foo");
    assert_eq!(
        resolved.as_deref(),
        Some(page_path.as_path()),
        "surviving owner's object mapping was dropped"
    );
}

#[test]
fn same_named_objects_are_kind_addressable() {
    for page_first in [false, true] {
        let index = FileIndex::new();
        let table_path = PathBuf::from("/tmp/c22/Foo.Table.al");
        let page_path = PathBuf::from("/tmp/c22/Foo.Page.al");
        let add_table = || {
            index.add_file(
                table_path.clone(),
                r#"table 50100 "Foo" { fields { } }"#.to_string(),
            )
        };
        let add_page = || {
            index.add_file(
                page_path.clone(),
                r#"page 50100 "Foo" { layout { } actions { } }"#.to_string(),
            )
        };
        if page_first {
            add_page();
            add_table();
        } else {
            add_table();
            add_page();
        }

        assert_eq!(
            index.object_path_of_kind("foo", &["table"]).as_deref(),
            Some(table_path.as_path()),
            "kind=table must resolve to the table (page_first={page_first})"
        );
        assert_eq!(
            index.object_path_of_kind("foo", &["page"]).as_deref(),
            Some(page_path.as_path()),
            "kind=page must resolve to the page (page_first={page_first})"
        );

        index.remove_file(&page_path);
        assert_eq!(
            index.object_path_of_kind("foo", &["table"]).as_deref(),
            Some(table_path.as_path()),
            "table must survive page deletion (page_first={page_first})"
        );
        assert!(index.object_path_of_kind("foo", &["page"]).is_none());
    }
}

#[test]
fn remove_file_drops_objects_mapping_when_owner() {
    let index = FileIndex::new();
    let path = PathBuf::from("/tmp/test/SoloFoo.al");
    index.add_file(path.clone(), r#"codeunit 50100 "SoloFoo" { }"#.to_string());
    assert!(index.find_by_object_name("solofoo").is_some());
    index.remove_file(&path);
    assert!(
        index.find_by_object_name("solofoo").is_none(),
        "owner removal should clear the mapping"
    );
}

/// three objects (table, page, codeunit) sharing a name all coexist
/// and are independently kind-addressable.
#[test]
fn three_kinds_same_name_coexist() {
    let index = FileIndex::new();
    let t = PathBuf::from("/c22/Foo.Table.al");
    let p = PathBuf::from("/c22/Foo.Page.al");
    let c = PathBuf::from("/c22/Foo.Codeunit.al");
    index.add_file(t.clone(), r#"table 50100 "Foo" { fields { } }"#.to_string());
    index.add_file(
        p.clone(),
        r#"page 50100 "Foo" { layout { } actions { } }"#.to_string(),
    );
    index.add_file(c.clone(), r#"codeunit 50100 "Foo" { }"#.to_string());

    assert_eq!(index.object_count(), 3);
    assert_eq!(index.object_paths("foo").len(), 3);
    assert_eq!(
        index.object_path_of_kind("foo", &["table"]).as_deref(),
        Some(t.as_path())
    );
    assert_eq!(
        index.object_path_of_kind("foo", &["page"]).as_deref(),
        Some(p.as_path())
    );
    assert_eq!(
        index.object_path_of_kind("foo", &["codeunit"]).as_deref(),
        Some(c.as_path())
    );
    assert!(index.object_path_of_kind("foo", &["enum"]).is_none());
}

/// AL allows several objects in one `.al` file; every one of them must be
/// visible to name lookup, not just the first.
#[test]
fn multiple_objects_in_one_file_are_all_indexed() {
    let index = FileIndex::new();
    let path = PathBuf::from("/multi/Pair.al");
    let content = r#"table 50100 "First Table"
{
fields { field(1; "No."; Code[20]) { } }
}

codeunit 50101 "Second Codeunit"
{
procedure SecondProc()
begin
end;
}
"#;
    index.add_file(path.clone(), content.to_string());

    assert_eq!(
        index.find_by_object_name("First Table").as_deref(),
        Some(path.as_path())
    );
    assert_eq!(
        index.find_by_object_name("Second Codeunit").as_deref(),
        Some(path.as_path()),
        "objects after the first must be name-resolvable"
    );
    assert_eq!(index.object_count(), 2);

    // `object_info` keeps its first-object meaning; `object_infos` has all.
    let first = index.object_info.get(&path).unwrap();
    assert_eq!(first.name, "First Table");
    drop(first);
    let all = index.object_infos.get(&path).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].name, "Second Codeunit");
    assert_eq!(all[1].id, Some(50101));
    drop(all);

    // Procedures from the second object are indexed too.
    assert!(index.lookup_procedures("SecondProc").is_some());

    // Removal cleans every object's mapping.
    index.remove_file(&path);
    assert!(index.find_by_object_name("First Table").is_none());
    assert!(index.find_by_object_name("Second Codeunit").is_none());
    assert_eq!(index.object_count(), 0);
}

/// Re-indexing a multi-object file must clear stale names for all of its
/// previous objects.
#[test]
fn reindex_multi_object_file_clears_all_old_names() {
    let index = FileIndex::new();
    let path = PathBuf::from("/multi/Renamed.al");
    index.add_file(
        path.clone(),
        "table 1 OldTable { }\ncodeunit 2 OldCodeunit { }\n".to_string(),
    );
    assert_eq!(index.object_count(), 2);

    index.add_file(
        path.clone(),
        "table 1 NewTable { }\ncodeunit 2 NewCodeunit { }\n".to_string(),
    );
    assert!(index.find_by_object_name("OldTable").is_none());
    assert!(index.find_by_object_name("OldCodeunit").is_none());
    assert!(index.find_by_object_name("NewTable").is_some());
    assert!(index.find_by_object_name("NewCodeunit").is_some());
    assert_eq!(index.object_count(), 2);
}

#[test]
fn reindex_object_rename_clears_old_name() {
    let index = FileIndex::new();
    let path = PathBuf::from("/c22/Renamed.al");
    index.add_file(
        path.clone(),
        r#"table 50100 "OldName" { fields { } }"#.to_string(),
    );
    assert!(index.find_by_object_name("oldname").is_some());

    index.add_file(
        path.clone(),
        r#"table 50100 "NewName" { fields { } }"#.to_string(),
    );
    assert!(
        index.find_by_object_name("oldname").is_none(),
        "old object name must not linger after a rename re-index"
    );
    assert_eq!(
        index.find_by_object_name("newname").as_deref(),
        Some(path.as_path())
    );
    assert_eq!(index.object_count(), 1, "no stale duplicate owner");
}

/// Lay out `<root>/app/app.json` and `<root>/test/app.json`, both declaring
/// `codeunit "Install"`, with the test app depending on the main app.
fn two_app_workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let app_dir = root.path().join("app");
    let test_dir = root.path().join("test");
    std::fs::create_dir_all(&app_dir).expect("create app dir");
    std::fs::create_dir_all(&test_dir).expect("create test dir");
    std::fs::write(
        app_dir.join("app.json"),
        r#"{"id":"11111111-1111-1111-1111-111111111111","name":"Main","dependencies":[]}"#,
    )
    .expect("write app.json");
    std::fs::write(
        test_dir.join("app.json"),
        r#"{"id":"22222222-2222-2222-2222-222222222222","name":"Test","dependencies":[{"id":"11111111-1111-1111-1111-111111111111","name":"Main"}]}"#,
    )
    .expect("write test app.json");

    let index_source = r#"codeunit 50100 "Install" { }"#.to_string();
    let app_file = app_dir.join("Install.Codeunit.al");
    let test_file = test_dir.join("Install.Codeunit.al");
    std::fs::write(&app_file, &index_source).expect("write app source");
    std::fs::write(&test_file, &index_source).expect("write test source");
    (root, app_file, test_file)
}

/// `app.json` accepts a GUID in three notations, so one app can be named in
/// two of them.
#[test]
fn the_index_reads_one_form_of_an_application_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.json");
    let manifest = r#"{"id":"{AAAAAAAA-1111-1111-1111-111111111111}",
        "preprocessorSymbols":["CLEAN"],"features":"wrong",
        "dependencies":[{"appId":"BBBBBBBB111111111111111111111111"}]}"#;
    std::fs::write(&path, manifest).unwrap();
    let identity = AppIdentity::read(&path).unwrap();
    assert_eq!(identity.id, "aaaaaaaa-1111-1111-1111-111111111111");
    assert_eq!(
        identity.dependency_ids,
        ["bbbbbbbb-1111-1111-1111-111111111111"]
    );
    assert_eq!(*identity.preprocessor_symbols, ["CLEAN".to_string()]);
}

#[test]
fn same_named_object_in_two_apps_keeps_both_owners() {
    let (_root, app_file, test_file) = two_app_workspace();
    let index = FileIndex::new();
    let source = r#"codeunit 50100 "Install" { }"#.to_string();
    index.add_file(app_file.clone(), source.clone());
    index.add_file(test_file.clone(), source);

    assert_eq!(
        index.object_count(),
        2,
        "one app's codeunit evicted the other app's"
    );
    let mut paths = index.object_paths("install");
    paths.sort();
    let mut expected = vec![app_file.clone(), test_file.clone()];
    expected.sort();
    assert_eq!(paths, expected);
}

#[test]
fn lookup_prefers_the_owner_in_the_referring_file_app() {
    let (_root, app_file, test_file) = two_app_workspace();
    for test_first in [false, true] {
        let index = FileIndex::new();
        let source = r#"codeunit 50100 "Install" { }"#.to_string();
        if test_first {
            index.add_file(test_file.clone(), source.clone());
            index.add_file(app_file.clone(), source);
        } else {
            index.add_file(app_file.clone(), source.clone());
            index.add_file(test_file.clone(), source);
        }

        let from_app = app_file.parent().unwrap().join("Other.Codeunit.al");
        let from_test = test_file.parent().unwrap().join("Other.Codeunit.al");
        assert_eq!(
            index.object_path_near("install", &from_app).as_deref(),
            Some(app_file.as_path())
        );
        assert_eq!(
            index.object_path_near("install", &from_test).as_deref(),
            Some(test_file.as_path())
        );
        assert_eq!(
            index
                .object_path_where("install", Some(&from_test), |kind| kind
                    .eq_ignore_ascii_case("codeunit"))
                .as_deref(),
            Some(test_file.as_path())
        );
    }
}

#[test]
fn lookup_falls_back_to_a_dependency_app() {
    let (_root, app_file, test_file) = two_app_workspace();
    let index = FileIndex::new();
    // Only the main app declares the object; the referring file is in the
    // test app, which depends on the main app.
    index.add_file(
        app_file.clone(),
        r#"codeunit 50100 "Install" { }"#.to_string(),
    );
    let unrelated = test_file.parent().unwrap().parent().unwrap().join("loose");
    std::fs::create_dir_all(&unrelated).expect("create dir");
    let loose_file = unrelated.join("Install.Codeunit.al");
    index.add_file(
        loose_file.clone(),
        r#"codeunit 50101 "Install" { }"#.to_string(),
    );

    let from_test = test_file.parent().unwrap().join("Other.Codeunit.al");
    assert_eq!(
        index.object_path_near("install", &from_test).as_deref(),
        Some(app_file.as_path()),
        "an app the referring app depends on must win over an unrelated file"
    );
}

#[test]
fn one_file_declaring_two_kinds_of_one_name_keeps_both() {
    let index = FileIndex::new();
    let path = PathBuf::from("/c22/Both.al");
    index.add_file(
        path.clone(),
        "table 50100 \"Foo\" { fields { } }\npage 50100 \"Foo\" { layout { } actions { } }"
            .to_string(),
    );
    assert_eq!(index.object_count(), 2);
    assert_eq!(
        index.object_path_of_kind("foo", &["table"]).as_deref(),
        Some(path.as_path())
    );
    assert_eq!(
        index.object_path_of_kind("foo", &["page"]).as_deref(),
        Some(path.as_path())
    );
}

#[test]
fn empty_index() {
    let index = FileIndex::new();
    assert!(index.is_empty());
    assert_eq!(index.len(), 0);
}

#[test]
fn find_nonexistent_object() {
    let index = FileIndex::new();
    assert!(index.find_by_object_name("does not exist").is_none());
}

#[test]
fn scan_ignores_non_al_files() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("readme.md"), "# Hello").unwrap();
    fs::write(dir.path().join("config.json"), "{}").unwrap();

    let index = FileIndex::new();
    let count = index.scan(dir.path()).unwrap();
    assert_eq!(count, 0);
    assert!(index.is_empty());
}

#[test]
fn reverse_index_maps_path_to_object() {
    let index = FileIndex::new();
    let path = PathBuf::from("/tmp/test/Reverse.al");
    let content = r#"codeunit 50400 "Reverse Test" { }"#.to_string();

    index.add_file(path.clone(), content);

    let obj_names = index.path_to_object.get(&path);
    assert!(obj_names.is_some());
    assert_eq!(
        obj_names.unwrap().value(),
        &vec!["reverse test".to_string()]
    );
}

#[test]
fn incremental_scan_first_call_behaves_like_full_scan() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(
        delta.changed.len(),
        3,
        "All 3 files should be indexed on first call"
    );
    assert_eq!(delta.removed.len(), 0);
    assert_eq!(index.len(), 3);
}

#[test]
fn incremental_scan_no_changes_produces_empty_delta() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.incremental_scan(dir.path()).unwrap();

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert!(
        delta.is_empty(),
        "No files should be re-indexed when nothing changed"
    );
    assert_eq!(index.len(), 3);
}

#[test]
fn incremental_scan_only_reparses_changed_file() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.incremental_scan(dir.path()).unwrap();
    assert_eq!(index.len(), 3);

    let table_path = dir.path().join("MyTestTable.al");
    let new_content = r#"table 50101 "My Modified Table"
{
fields
{
    field(1; "Code"; Code[20]) { }
}
}
"#;

    fs::write(&table_path, new_content).unwrap();

    // The size change makes the metadata snapshot differ even on coarse filesystems.

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(
        delta.changed.len(),
        1,
        "Only 1 file should be re-indexed after a single modification"
    );
    assert_eq!(delta.removed.len(), 0);
    assert_eq!(delta.changed[0], table_path);

    assert!(
        index.find_by_object_name("my modified table").is_some(),
        "New object name should be findable after incremental re-index"
    );
    assert!(
        index.find_by_object_name("my test table").is_none(),
        "Old object name should be removed after file is re-indexed"
    );
    assert_eq!(index.len(), 3);
}

#[test]
fn incremental_scan_tells_a_body_edit_from_a_topology_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Mgt.Codeunit.al");
    let body = |statement: &str, procedure: &str| {
        format!(
            "codeunit 50100 Mgt\n{{\n    procedure {procedure}()\n    begin\n        {statement}\n    end;\n}}\n"
        )
    };
    fs::write(&path, body("Message('a');", "Run")).unwrap();
    let index = FileIndex::new();
    index.incremental_scan(dir.path()).unwrap();

    fs::write(&path, body("Message('a longer body');", "Run")).unwrap();
    let delta = index.incremental_scan(dir.path()).unwrap();
    assert_eq!(delta.changed, vec![path.clone()]);
    assert!(
        !delta.topology_changed,
        "a body-only edit keeps the topology"
    );

    fs::write(&path, body("Message('a longer body');", "RunAll")).unwrap();
    let delta = index.incremental_scan(dir.path()).unwrap();
    assert!(delta.topology_changed, "a renamed procedure changes it");

    fs::remove_file(&path).unwrap();
    let delta = index.incremental_scan(dir.path()).unwrap();
    assert_eq!(delta.removed, vec![path]);
    assert!(delta.topology_changed, "a removed file changes it");
}

/// The daemon runs this scan before every request. An entry added in
/// memory has no file to find, and dropping it emptied the workspace a
/// caller had just described.
#[test]
fn incremental_scan_keeps_an_entry_that_never_came_from_disk() {
    let dir = setup_test_dir();
    let index = FileIndex::new();
    index.incremental_scan(dir.path()).unwrap();
    let in_memory = dir.path().join("InMemory.Codeunit.al");
    index.add_file(in_memory.clone(), "codeunit 50150 InMemory { }".to_string());

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert!(delta.removed.is_empty(), "{:?}", delta.removed);
    assert!(index.files.contains_key(&in_memory));
}

#[test]
fn incremental_scan_detects_new_file() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.incremental_scan(dir.path()).unwrap();
    assert_eq!(index.len(), 3);

    let new_path = dir.path().join("NewReport.al");
    fs::write(&new_path, r#"report 50100 "New Report" { }"#).unwrap();

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(
        delta.changed.len(),
        1,
        "The new file should appear in changed"
    );
    assert_eq!(delta.removed.len(), 0);
    assert_eq!(index.len(), 4, "Total file count should increase by 1");
    assert!(index.get_content(&new_path).is_some());
}

#[test]
fn scan_removes_files_deleted_between_scans() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.scan(dir.path()).unwrap();
    assert_eq!(index.len(), 3);
    assert!(index.find_by_object_name("my test page").is_some());

    let page_path = dir.path().join("MyTestPage.al");
    fs::remove_file(&page_path).unwrap();

    let count = index.scan(dir.path()).unwrap();

    assert_eq!(count, 2, "scan() walks only files still on disk");
    assert_eq!(index.len(), 2, "deleted file must be dropped from index");
    assert!(
        index.find_by_object_name("my test page").is_none(),
        "deleted file's object-name entry must be cleared"
    );
    assert!(
        index.get_content(&page_path).is_none(),
        "deleted file's content cache must be cleared"
    );
}

#[test]
fn scan_preserves_files_still_present() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.scan(dir.path()).unwrap();
    let initial_len = index.len();
    assert_eq!(initial_len, 3);

    index.scan(dir.path()).unwrap();
    assert_eq!(
        index.len(),
        initial_len,
        "re-scan with no on-disk changes must not drop entries"
    );
    assert!(index.find_by_object_name("my test page").is_some());
    assert!(index.find_by_object_name("my test table").is_some());
}

#[test]
fn incremental_scan_removes_deleted_file() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.incremental_scan(dir.path()).unwrap();
    assert_eq!(index.len(), 3);

    let page_path = dir.path().join("MyTestPage.al");
    fs::remove_file(&page_path).unwrap();

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(delta.changed.len(), 0);
    assert_eq!(
        delta.removed.len(),
        1,
        "Deleted file should appear in removed"
    );
    assert_eq!(delta.removed[0], page_path);
    assert_eq!(index.len(), 2, "Total file count should decrease by 1");
    assert!(
        index.find_by_object_name("my test page").is_none(),
        "Deleted file's object should no longer be in index"
    );
    assert!(index.get_content(&page_path).is_none());
}

/// Verify that renaming a file (delete old, create new) is handled correctly.
#[test]
fn incremental_scan_handles_file_rename() {
    let dir = setup_test_dir();
    let index = FileIndex::new();

    index.incremental_scan(dir.path()).unwrap();

    let old_path = dir.path().join("MyTestTable.al");
    let new_path = dir.path().join("RenamedTable.al");

    let content = index.get_content(&old_path).unwrap();
    fs::remove_file(&old_path).unwrap();
    fs::write(&new_path, &content).unwrap();

    let delta = index.incremental_scan(dir.path()).unwrap();

    assert_eq!(delta.removed.len(), 1, "Old path should be removed");
    assert_eq!(delta.changed.len(), 1, "New path should be added");
    assert_eq!(delta.removed[0], old_path);
    assert_eq!(delta.changed[0], new_path);

    assert!(index.get_content(&new_path).is_some());
    assert!(index.get_content(&old_path).is_none());
}

#[test]
fn scan_delta_helpers() {
    let mut delta = ScanDelta::default();
    assert!(delta.is_empty());
    assert_eq!(delta.total(), 0);

    delta.changed.push(PathBuf::from("/a.al"));
    assert!(!delta.is_empty());
    assert_eq!(delta.total(), 1);

    delta.removed.push(PathBuf::from("/b.al"));
    assert_eq!(delta.total(), 2);
}

#[test]
fn concurrent_add_and_read_files() {
    use std::sync::Arc;
    use std::thread;

    let index = Arc::new(FileIndex::new());

    let mut handles = Vec::new();
    for i in 0..10 {
        let idx = Arc::clone(&index);
        handles.push(thread::spawn(move || {
            let path = PathBuf::from(format!("/test/src/CU{i}.al"));
            let content =
                format!(r#"codeunit 5010{i} "CU{i}" {{ procedure Proc{i}() begin end; }}"#);
            idx.add_file(path, content);
        }));
    }

    for _ in 0..5 {
        let idx = Arc::clone(&index);
        handles.push(thread::spawn(move || {
            // These may or may not see partially-written state — should never panic
            let _count = idx.files.len();
            let _obj = idx.object_path("cu0");
            let _proc = idx.procedures.get("proc0");
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(index.files.len(), 10);
}

#[test]
fn concurrent_add_and_remove() {
    use std::sync::Arc;
    use std::thread;

    let index = Arc::new(FileIndex::new());

    for i in 0..10 {
        let path = PathBuf::from(format!("/test/src/T{i}.al"));
        let content =
            format!(r#"table 5010{i} "T{i}" {{ fields {{ field(1; "No."; Code[20]) {{ }} }} }}"#);
        index.add_file(path, content);
    }
    assert_eq!(index.files.len(), 10);

    let mut handles = Vec::new();
    for i in 0..5 {
        let idx = Arc::clone(&index);
        handles.push(thread::spawn(move || {
            idx.remove_file(&PathBuf::from(format!("/test/src/T{i}.al")));
        }));
    }
    for i in 10..15 {
        let idx = Arc::clone(&index);
        handles.push(thread::spawn(move || {
            let path = PathBuf::from(format!("/test/src/T{i}.al"));
            let content = format!(
                r#"table 5010{i} "T{i}" {{ fields {{ field(1; "No."; Code[20]) {{ }} }} }}"#
            );
            idx.add_file(path, content);
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    // 5 removed + 5 added = 10 total
    assert_eq!(index.files.len(), 10);
}

#[test]
fn rapid_fire_procedure_index_updates() {
    let index = FileIndex::new();

    for i in 0..50 {
        let path = PathBuf::from("/test/src/Rapid.al");
        let content = format!(r#"codeunit 50100 "Rapid" {{ procedure Version{i}() begin end; }}"#);
        index.add_file(path, content);
    }

    let procs = index.procedures.get("version49");
    assert!(procs.is_some(), "latest procedure should be in index");
    let old = index.procedures.get("version0");
    assert!(old.is_none(), "old procedure should have been removed");
}

#[test]
fn get_cached_parse_pair_is_always_coherent() {
    // Sanity: a freshly indexed file returns a (text, tree) pair where the
    // tree spans exactly the returned text. This is the invariant that
    // get_cached_parse relies on to detect a torn text/tree race.
    let index = FileIndex::new();
    let path = PathBuf::from("/test/src/Coherent.al");
    let content = r#"codeunit 50100 "Coherent" { procedure P() begin end; }"#.to_string();
    index.add_file(path.clone(), content.clone());

    let (text, tree) = index.get_cached_parse(&path).expect("indexed");
    assert_eq!(text, content);
    assert_eq!(tree.root_node().end_byte(), text.len());
}

#[test]
fn equal_length_reindex_returns_coherent_new_pair() {
    let index = FileIndex::new();
    let path = PathBuf::from("/test/src/Eq.al");
    let a = r#"codeunit 50100 "Eq" { procedure Aaa() begin end; }"#.to_string();
    let b = r#"codeunit 50100 "Eq" { procedure Bbb() begin end; }"#.to_string();
    assert_eq!(a.len(), b.len(), "test contents must be equal length");

    index.add_file(path.clone(), a.clone());
    let (t1, _) = index.get_cached_parse(&path).unwrap();
    assert_eq!(t1, a);

    index.add_file(path.clone(), b.clone());
    let (t2, tree2) = index.get_cached_parse(&path).unwrap();
    assert_eq!(t2, b, "must return the re-indexed content, not stale text");
    // The tree came from the same Arc as the text, so its span matches.
    assert_eq!(tree2.root_node().end_byte(), t2.len());
}

#[test]
fn replace_with_removes_old_entries_and_moves_all_secondary_indexes() {
    let active = FileIndex::new();
    let old = PathBuf::from("/old/Old.al");
    active.add_file(
        old.clone(),
        r#"codeunit 50100 Old { procedure OldProcedure() begin end; }"#.to_string(),
    );

    let staged = FileIndex::new();
    let new = PathBuf::from("/new/New.al");
    staged.add_file(
        new.clone(),
        r#"codeunit 50101 New { procedure NewProcedure() begin end; }"#.to_string(),
    );

    active.replace_with(staged);

    assert!(active.get_content(&old).is_none());
    assert!(active.find_by_object_name("Old").is_none());
    assert!(active.lookup_procedures("OldProcedure").is_none());
    assert!(active.get_content(&new).is_some());
    assert_eq!(
        active.find_by_object_name("New").as_deref(),
        Some(new.as_path())
    );
    assert_eq!(
        active
            .lookup_procedures("NewProcedure")
            .expect("procedure secondary index")
            .len(),
        1
    );
    assert!(active.get_cached_parse(&new).is_some());
    assert!(active.get_cached_symbols(&new).is_some());
}

#[test]
fn get_cached_parse_never_returns_torn_pair_under_concurrency() {
    use std::sync::Arc;
    use std::thread;

    let index = Arc::new(FileIndex::new());
    let path = PathBuf::from("/test/src/Race.al");

    index.add_file(
        path.clone(),
        r#"codeunit 50100 "Race" { procedure A() begin end; }"#.to_string(),
    );

    let mut handles = Vec::new();

    // Writer: continually re-index the same path with content of varying
    // length so a torn (old_text, new_tree) pair would fail the
    // end_byte()==len() invariant.
    for w in 0..4 {
        let idx = Arc::clone(&index);
        let p = path.clone();
        handles.push(thread::spawn(move || {
            for i in 0..200 {
                let pad = "X".repeat((w * 200 + i) % 97);
                let content = format!(
                    r#"codeunit 50100 "Race" {{ procedure A{i}() begin Message('{pad}'); end; }}"#
                );
                idx.add_file(p.clone(), content);
            }
        }));
    }

    for _ in 0..4 {
        let idx = Arc::clone(&index);
        let p = path.clone();
        handles.push(thread::spawn(move || {
            for _ in 0..400 {
                if let Some((text, tree)) = idx.get_cached_parse(&p) {
                    assert_eq!(
                        tree.root_node().end_byte(),
                        text.len(),
                        "get_cached_parse returned a torn text/tree pair"
                    );
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
}

/// A scan parses each file with the `preprocessorSymbols` of its own app, so a
/// procedure under `#if` on a symbol the app defines is indexed.
#[test]
fn scan_uses_the_preprocessor_symbols_of_the_owning_app() {
    let dir = tempfile::tempdir().unwrap();
    let source = "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    begin\n    end;\n#endif\n}\n";
    for (app, symbols) in [("defines", r#"["CLEAN24"]"#), ("plain", "[]")] {
        let root = dir.path().join(app);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("app.json"),
            format!(r#"{{"id":"00000000-0000-0000-0000-00000000000{}","name":"{app}","preprocessorSymbols":{symbols}}}"#, app.len()),
        )
        .unwrap();
        fs::write(root.join("src").join("C.Codeunit.al"), source).unwrap();
    }

    let index = FileIndex::new();
    index.scan(dir.path()).unwrap();
    let owners: Vec<PathBuf> = index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .into_iter()
        .map(|procedure| procedure.file)
        .collect();
    assert_eq!(
        owners,
        vec![dir.path().join("defines").join("src").join("C.Codeunit.al")],
        "only the app that defines CLEAN24 has NewApi"
    );
}

/// Editing `preprocessorSymbols` in `app.json` reparses the app's files on the
/// next incremental scan, even though the `.al` files did not change.
#[test]
fn incremental_scan_reparses_files_when_app_symbols_change() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    let app_json = |symbols: &str| {
        format!(
            r#"{{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":{symbols}}}"#
        )
    };
    fs::write(root.join("app.json"), app_json("[]")).unwrap();
    let file = root.join("src").join("C.Codeunit.al");
    fs::write(
        &file,
        "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    begin\n    end;\n#endif\n}\n",
    )
    .unwrap();

    let index = FileIndex::new();
    index.scan(root).unwrap();
    assert!(index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .is_empty());

    fs::write(root.join("app.json"), app_json(r#"["CLEAN24"]"#)).unwrap();
    let delta = index.incremental_scan(root).unwrap();

    assert_eq!(delta.changed, vec![file.clone()]);
    let owners: Vec<PathBuf> = index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .into_iter()
        .map(|procedure| procedure.file)
        .collect();
    assert_eq!(owners, vec![file]);
}

/// An `app.json` added in a subfolder after the first scan takes the files
/// under it. Their preprocessor symbols change, so the next incremental scan
/// reparses them and lists them as changed.
#[test]
fn nested_app_added_after_the_first_scan_takes_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"outer","preprocessorSymbols":[]}"#,
    )
    .unwrap();
    let file = sub.join("C.Codeunit.al");
    fs::write(
        &file,
        "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    begin\n    end;\n#endif\n}\n",
    )
    .unwrap();
    // Older than the racy window, so only the owner change can reparse the file.
    let old = SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();

    let index = FileIndex::new();
    index.scan(root).unwrap();
    assert!(index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .is_empty());

    fs::write(
        sub.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000002","name":"inner","preprocessorSymbols":["CLEAN24"]}"#,
    )
    .unwrap();
    let delta = index.incremental_scan(root).unwrap();

    assert_eq!(delta.changed, vec![file.clone()]);
    let owners: Vec<PathBuf> = index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .into_iter()
        .map(|procedure| procedure.file)
        .collect();
    assert_eq!(owners, vec![file]);
}

/// An `app.json` over the size cap is refused. The refresh keeps the identity
/// the app already had, so the oversized manifest does not change how its
/// files parse.
#[test]
fn oversized_app_json_keeps_the_last_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":[]}"#,
    )
    .unwrap();
    fs::write(
        root.join("src").join("C.Codeunit.al"),
        "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    begin\n    end;\n#endif\n}\n",
    )
    .unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();

    // Valid JSON that declares CLEAN24, padded past the cap.
    let padding = "x".repeat(usize::try_from(MAX_APP_JSON_BYTES).unwrap());
    fs::write(
        root.join("app.json"),
        format!(
            r#"{{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":["CLEAN24"],"padding":"{padding}"}}"#
        ),
    )
    .unwrap();
    index.incremental_scan(root).unwrap();

    let symbols_kept = index
        .apps
        .get(root)
        .expect("the app keeps its identity")
        .preprocessor_symbols
        .is_empty();
    assert!(symbols_kept, "the refused manifest changed the identity");
    assert!(index
        .lookup_procedures("NewApi")
        .unwrap_or_default()
        .is_empty());
}

/// A FIFO named `app.json` must not block the refresh. Opening it for a read
/// waits for a writer, so the refresh runs on a thread the test can give up on.
#[cfg(unix)]
#[test]
fn fifo_app_json_does_not_block_the_refresh() {
    fn make_fifo(path: &std::path::Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // Safety: `name` is a NUL terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::create_dir_all(root.join("src")).unwrap();
    let app_json = root.join("app.json");
    fs::write(
        &app_json,
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":[]}"#,
    )
    .unwrap();
    fs::write(
        root.join("src").join("C.Codeunit.al"),
        "codeunit 50100 C\n{\n}\n",
    )
    .unwrap();
    let index = std::sync::Arc::new(FileIndex::new());
    index.scan(&root).unwrap();

    fs::remove_file(&app_json).unwrap();
    make_fifo(&app_json);

    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::sync::Arc::clone(&index);
    let worker_root = root.clone();
    std::thread::spawn(move || {
        let refused = AppIdentity::read(&worker_root.join("app.json")).is_err();
        let scanned = worker.incremental_scan(&worker_root).is_ok();
        tx.send((refused, scanned)).unwrap();
    });
    let (refused, scanned) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the refresh blocked on the FIFO app.json");
    assert!(refused, "a FIFO app.json is refused, not read");
    assert!(scanned, "the scan completes past the FIFO app.json");
}

/// A scan that fails after an `app.json` edit keeps the old
/// identity, so the next scan still reparses the app's files with the new
/// symbols.
#[test]
fn a_failed_scan_keeps_the_app_change_for_the_next_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let app_json = |symbols: &str| {
        format!(
            r#"{{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":{symbols}}}"#
        )
    };
    fs::write(root.join("app.json"), app_json("[]")).unwrap();
    let old = SystemTime::now() - std::time::Duration::from_secs(60);
    let mut files = Vec::new();
    for name in ["A", "B"] {
        let file = root.join(format!("{name}.Codeunit.al"));
        fs::write(
            &file,
            format!(
                "codeunit 5010{} {name}\n{{\n#if CLEAN24\n    procedure New{name}()\n    begin\n    end;\n#endif\n}}\n",
                files.len()
            ),
        )
        .unwrap();
        // Older than the racy window, so only the app change can reparse it.
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        files.push(file);
    }
    let index = FileIndex::new();
    index.scan(root).unwrap();
    fs::write(root.join("app.json"), app_json(r#"["CLEAN24"]"#)).unwrap();

    let failing = files[1].clone();
    let result = index.incremental_scan_with(root, |path, metadata| {
        if path == failing {
            return Err(ScanError::InspectPath {
                path: path.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            });
        }
        read_stable_file(path, metadata)
    });
    assert!(result.is_err());

    let mut delta = index.incremental_scan(root).unwrap();
    delta.changed.sort();
    assert_eq!(delta.changed, files);
    assert!(index
        .lookup_procedures("NewA")
        .is_some_and(|found| !found.is_empty()));
    assert_eq!(&*index.preprocessor_symbols_for(&files[0]), ["CLEAN24"]);
}

/// A file removed after it was read changed during the scan. It is marked
/// racy and does not fail the scan.
#[test]
fn a_file_removed_after_its_read_changed_during_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("Gone.Codeunit.al");
    assert!(matches!(
        metadata_after_read(&gone),
        Err(ScanError::ChangedDuringScan { .. })
    ));
}

/// A file removed between its read and the check after it, during an
/// incremental scan, is marked racy and does not fail the scan.
#[test]
fn a_file_removed_after_its_read_in_a_scan_does_not_fail_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("Gone.Codeunit.al");
    fs::write(&file, "codeunit 50100 Gone\n{\n}\n").unwrap();
    let index = FileIndex::new();
    let delta = index
        .incremental_scan_with(root, |path, metadata| {
            read_stable_file_with(path, metadata, |path| {
                let content = fs::read(path);
                fs::remove_file(path).unwrap();
                content
            })
        })
        .expect("a removed file does not fail the scan");
    assert!(delta.changed.is_empty());
    assert!(index.racy.contains(&file));
}

/// A scan that stops on an inspect error keeps the old app owners, so the
/// next scan still reports a file whose owning app changed.
#[test]
fn a_scan_stopped_by_an_inspect_error_keeps_the_owner_change_for_the_next_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("A.Codeunit.al");
    fs::write(&file, "codeunit 50100 A\n{\n}\n").unwrap();
    // Older than the racy window, so only the owner change can reread it.
    let old = SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    assert_eq!(index.app_root_for(&file), None);

    fs::write(
        sub.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000002","name":"sub"}"#,
    )
    .unwrap();
    let result = index.incremental_scan_with(root, |path, _| {
        Err(ScanError::InspectPath {
            path: path.to_path_buf(),
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        })
    });
    assert!(result.is_err());

    let delta = index.incremental_scan(root).unwrap();
    assert_eq!(delta.changed, std::slice::from_ref(&file));
    assert_eq!(index.app_root_for(&file), Some(sub));
}

/// Two apps declare `codeunit Install` and the referring file belongs to
/// neither, so both owners rank the same. The answer is the first by path in
/// either index order.
#[test]
fn owners_that_rank_the_same_resolve_by_path_in_any_index_order() {
    let (_root, app_file, test_file) = two_app_workspace();
    let from = test_file
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("loose")
        .join("Caller.Codeunit.al");
    let expected = std::cmp::min(app_file.clone(), test_file.clone());
    for test_first in [false, true] {
        let index = FileIndex::new();
        let source = r#"codeunit 50100 "Install" { }"#.to_string();
        if test_first {
            index.add_file(test_file.clone(), source.clone());
            index.add_file(app_file.clone(), source);
        } else {
            index.add_file(app_file.clone(), source.clone());
            index.add_file(test_file.clone(), source);
        }
        assert_eq!(
            index.object_path_near("install", &from).as_deref(),
            Some(expected.as_path()),
            "test app indexed first: {test_first}"
        );
    }
}

/// A table extension may share its name with a table. A lookup that accepts
/// both kinds finds the table, whatever the paths.
#[test]
fn an_object_wins_a_rank_tie_over_an_extension_of_its_name() {
    let index = FileIndex::new();
    index.add_file(
        PathBuf::from("/project/b_table.al"),
        "table 50100 Foo { }".to_string(),
    );
    index.add_file(
        PathBuf::from("/project/a_extension.al"),
        "tableextension 50101 Foo extends Customer { }".to_string(),
    );
    assert_eq!(
        index
            .object_path_where("Foo", None, |kind| kind
                .to_ascii_lowercase()
                .starts_with("table"))
            .as_deref(),
        Some(Path::new("/project/b_table.al"))
    );
}

#[test]
fn watched_manifest_only_reparses_its_own_conditional_sources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("nested")).unwrap();
    let manifest = root.join("app.json");
    let main = root.join("Main.al");
    let plain = root.join("Plain.al");
    let nested = root.join("nested/Sibling.al");
    let source =
        "codeunit 50100 Main\n{\n#if FEATURE\nprocedure EnabledPath()\nbegin\nend;\n#endif\n}";
    fs::write(&manifest, r#"{"id":"root"}"#).unwrap();
    fs::write(root.join("nested/app.json"), r#"{"id":"child"}"#).unwrap();
    fs::write(&main, source).unwrap();
    fs::write(&plain, "codeunit 50101 Plain { }").unwrap();
    fs::write(&nested, source.replace("50100 Main", "50102 Sibling")).unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    let before = [&main, &plain, &nested].map(|path| index.cached_parse_entry(path).unwrap());
    assert!(index.lookup_procedures("EnabledPath").is_none());

    fs::write(&manifest, r#"{"id":"root","version":"1.0.0.1"}"#).unwrap();
    assert!(index.stage_manifest(&manifest).is_none());
    fs::write(
        &manifest,
        r#"{"id":"root","preprocessorSymbols":["FEATURE"]}"#,
    )
    .unwrap();
    let change = index.stage_manifest(&manifest).unwrap();
    assert!(index.apply_manifest(change));
    let owners = index.lookup_procedures("EnabledPath").unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].file, main);
    for (i, path) in [&main, &plain, &nested].into_iter().enumerate() {
        let current = index.cached_parse_entry(path).unwrap();
        assert_eq!(std::sync::Arc::ptr_eq(&before[i], &current), i != 0);
    }
    fs::write(&manifest, r#"{"id":"root","#).unwrap();
    assert!(index.stage_manifest(&manifest).is_none());
    assert!(index.lookup_procedures("EnabledPath").is_some());
}

#[test]
fn creating_and_removing_a_nested_manifest_moves_the_source_between_apps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("inner")).unwrap();
    fs::write(
        root.join("app.json"),
        r#"{"id":"parent","preprocessorSymbols":["FEATURE"]}"#,
    )
    .unwrap();
    let file = root.join("inner/Example.al");
    let manifest = root.join("inner/app.json");
    fs::write(
        &file,
        "codeunit 50100 Example\n{\n#if FEATURE\nprocedure Outer()\nbegin\nend;\n#endif\n}",
    )
    .unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    assert!(index.lookup_procedures("Outer").is_some());
    fs::write(&manifest, r#"{"id":"inner"}"#).unwrap();
    assert!(index.apply_manifest(index.stage_manifest(&manifest).unwrap()));
    assert!(index.lookup_procedures("Outer").is_none());
    assert_eq!(index.app_root_for(&file).unwrap(), root.join("inner"));
    fs::remove_file(&manifest).unwrap();
    assert!(index.apply_manifest(index.stage_manifest(&manifest).unwrap()));
    assert!(index.lookup_procedures("Outer").is_some());
    assert_eq!(index.app_root_for(&file).unwrap(), root);
}

#[test]
fn only_manifests_with_scanned_parents_reach_the_watcher() {
    let root = Path::new("/workspace");
    assert!(is_scanned_manifest(root, &root.join("app.json")));
    assert!(is_scanned_manifest(root, &root.join("child/app.json")));
    for file in [
        "../app.json",
        ".alpackages/app.json",
        "node_modules/app.json",
        "app.json.bak",
    ] {
        assert!(!is_scanned_manifest(root, &root.join(file)), "{file}");
    }
}

#[test]
fn target_only_saves_update_the_caller_without_reparsing_or_changing_nested_apps() {
    use al_types::app_json::Target;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nested = root.join("child");
    fs::create_dir(&nested).unwrap();
    let manifest = root.join("app.json");
    let page = root.join("Card.al");
    let child = nested.join("Child.al");
    fs::write(&manifest, "{}").unwrap();
    fs::write(nested.join("app.json"), r#"{"target":"OnPrem"}"#).unwrap();
    fs::write(&page, "page 50100 Card { }").unwrap();
    fs::write(&child, "page 50101 Child { }").unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    let parse = index.cached_parse_entry(&page).unwrap();
    assert_eq!(index.target_for(&page), Target::Cloud);
    for (value, expected) in [
        (r#"{"target":"OnPrem"}"#, Target::OnPrem),
        (r#"{"target":"Cloud"}"#, Target::Cloud),
    ] {
        fs::write(&manifest, value).unwrap();
        assert!(index.apply_manifest(index.stage_manifest(&manifest).unwrap()));
        assert_eq!(index.target_for(&page), expected);
        assert_eq!(index.target_for(&child), Target::OnPrem);
        assert!(std::sync::Arc::ptr_eq(
            &parse,
            &index.cached_parse_entry(&page).unwrap()
        ));
    }
}

#[test]
fn implicit_with_tracks_feature_only_saves_in_the_owning_app() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nested = root.join("child");
    fs::create_dir(&nested).unwrap();
    let manifest = root.join("app.json");
    let page = root.join("Card.al");
    let child = nested.join("Child.al");
    fs::write(&manifest, "{}").unwrap();
    fs::write(nested.join("app.json"), "{}").unwrap();
    fs::write(&page, "page 50100 Card { }").unwrap();
    fs::write(&child, "page 50101 Child { }").unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    let parse = index.cached_parse_entry(&page).unwrap();
    assert!(!index.no_implicit_with_for(&page));
    for (text, enabled) in [
        (r#"{"features":["TranslationFile","NoImplicitWith"]}"#, true),
        (r#"{"features":["TranslationFile"]}"#, false),
    ] {
        fs::write(&manifest, text).unwrap();
        assert!(index.apply_manifest(index.stage_manifest(&manifest).unwrap()));
        assert_eq!(index.no_implicit_with_for(&page), enabled);
        assert!(!index.no_implicit_with_for(&child));
        assert!(std::sync::Arc::ptr_eq(
            &parse,
            &index.cached_parse_entry(&page).unwrap()
        ));
    }
}

#[test]
fn runtime_only_manifest_saves_leave_parses_and_nested_targets_intact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nested = root.join("child");
    fs::create_dir(&nested).unwrap();
    let manifest = root.join("app.json");
    let page = root.join("Card.al");
    let report = nested.join("Nested.al");
    fs::write(&manifest, r#"{"runtime":"9.2"}"#).unwrap();
    fs::write(nested.join("app.json"), r#"{"runtime":"13.0"}"#).unwrap();
    fs::write(&page, "page 50100 Card { }").unwrap();
    fs::write(&report, "report 50100 Demo { }").unwrap();
    let index = FileIndex::new();
    index.scan(root).unwrap();
    let parse = index.cached_parse_entry(&page).unwrap();
    assert_eq!(index.runtime_for(&page), Some((9, 2)));
    assert_eq!(index.runtime_for(&report), Some((13, 0)));
    fs::write(&manifest, r#"{"runtime":"11.0"}"#).unwrap();
    assert!(index.apply_manifest(index.stage_manifest(&manifest).unwrap()));
    assert_eq!(index.runtime_for(&page), Some((11, 0)));
    assert_eq!(index.runtime_for(&report), Some((13, 0)));
    assert!(std::sync::Arc::ptr_eq(
        &parse,
        &index.cached_parse_entry(&page).unwrap()
    ));
    fs::write(&manifest, r#"{"runtime":"1"#).unwrap();
    assert!(index.stage_manifest(&manifest).is_none());
    assert_eq!(index.runtime_for(&page), Some((11, 0)));
}
