//! Replay Zed's version-zero open, incremental edits, atomic write, watcher
//! notification, and didSave. Only the provider is open. A workspace test
//! must observe reports for the consumer without ever opening it.
#[path = "support/subscribers.rs"]
mod subscribers;

use al_test_harness::LspClient;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const SOURCE: &str = "src/#1 Été/Main.Codeunit.al";
const OTHER: &str = "src/#1 Été/Other.Codeunit.al";
const CLEAN: &str = "codeunit 50102 Main\n{\n    procedure Amount(): Integer\n    begin\n        exit(43);\n    end;\n}\n";

fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("src/#1 Été")).unwrap();
    fs::write(
        root.path().join("app.json"),
        r#"{
        "id":"81226084-6162-45bb-943c-f5873831169a",
        "name":"Save Test","publisher":"Tests","version":"1.0.0.0",
        "platform":"1.0.0.0","application":"26.0.0.0","runtime":"13.0",
        "idRanges":[{"from":50100,"to":50199}]
    }"#,
    )
    .unwrap();
    root
}

fn replace(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    let tmp = path.with_extension("saving");
    fs::write(&tmp, text).unwrap();
    fs::rename(tmp, path).unwrap();
}

/// Keep the last publication per file just as the editor does. An absent
/// report is different from an explicit empty list that clears an error.
#[derive(Default, Debug)]
struct Problems(HashMap<String, (Option<i32>, Vec<Value>)>);

impl Problems {
    fn compiler_reports(&self, uri: &str, broken: usize) -> bool {
        // The native binder can report AL0118 first, before the Microsoft
        // pass. The unchanged error also catches spurious clear-alls.
        self.has(uri, None, "AL0118", 1)
            && self.has(uri, None, "AL0132", broken)
            && self.0[uri]
                .1
                .iter()
                .filter(|item| matches!(item["code"].as_str(), Some("AL0118" | "AL0132")))
                .all(|item| item["source"] == "al-analyzer")
    }

    fn has(&self, uri: &str, version: Option<i32>, code: &str, count: usize) -> bool {
        self.0.get(uri).is_some_and(|(seen, items)| {
            *seen == version && items.iter().filter(|item| item["code"] == code).count() == count
        })
    }

    fn transaction_ranges(&self, uri: &str) -> Vec<(&str, u64, u64, u64)> {
        let mut ranges = Vec::new();
        for d in &self.0[uri].1 {
            let Some(code @ ("AL-NL003" | "AL-NL004")) = d["code"].as_str() else {
                continue;
            };
            let range = &d["range"];
            assert_eq!(range["start"]["line"], range["end"]["line"]);
            ranges.push((
                code,
                range["start"]["line"].as_u64().unwrap(),
                range["start"]["character"].as_u64().unwrap(),
                range["end"]["character"].as_u64().unwrap(),
            ));
        }
        ranges.sort_unstable_by_key(|&(_, line, column, _)| (line, column));
        ranges
    }

    async fn until(
        &mut self,
        client: &mut LspClient,
        step: &str,
        limit: Duration,
        ready: impl Fn(&Self) -> bool,
    ) {
        let start = Instant::now();
        while !ready(self) {
            let Some(remaining) = limit.checked_sub(start.elapsed()) else {
                panic!("{step} after {:?}: {self:#?}", start.elapsed());
            };
            let Some((method, params)) = client.next_notification(remaining).await else {
                panic!("{step} after {:?}: {self:#?}", start.elapsed());
            };
            if method != "textDocument/publishDiagnostics" {
                continue;
            }
            let uri = params["uri"].as_str().unwrap();
            let version = serde_json::from_value(params["version"].clone()).unwrap();
            let items = params["diagnostics"].as_array().unwrap();
            for item in items {
                assert!(
                    !matches!(item["code"].as_str(), Some("AL-NL000" | "AL-NC000")),
                    "{step} {uri}: {item}"
                );
            }
            self.0.insert(uri.to_owned(), (version, items.clone()));
        }
    }
}

const TRANSACTIONS: &str = "codeunit 50102 Main
{
    [TryFunction]
    local procedure Attempt()
    var
        Entry: Record Customer;
    begin
        Entry.Modify();
        /* 🦀 */ Commit();
        Commit();
    end;
    local procedure Commit(Value: Integer)
    begin
    end;
}
";

async fn open_transactions() -> (tempfile::TempDir, LspClient, Problems) {
    open_warnings(TRANSACTIONS, 2, 1).await
}

async fn open_warnings(
    original: &str,
    commits: usize,
    writes: usize,
) -> (tempfile::TempDir, LspClient, Problems) {
    let root = project();
    replace(root.path(), SOURCE, original);
    let mut client = LspClient::spawn_zed(
        root.path(),
        json!({"al": {
            "diagnosticsScope": "openFiles", "diagnosticsTrigger": "continuous",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false,
            "nativeLintRules": {"AL-NL003": true, "AL-NL004": true}
        }}),
    )
    .await
    .unwrap();
    let uri = client.file_uri(SOURCE);
    let mut problems = Problems::default();
    assert_eq!(client.open_file_no_wait(SOURCE, original).await, 0);
    let limit = Duration::from_secs(10);
    problems
        .until(&mut client, "initial warnings", limit, |p| {
            p.has(&uri, Some(0), "AL-NL003", commits) && p.has(&uri, Some(0), "AL-NL004", writes)
        })
        .await;

    (root, client, problems)
}

#[tokio::test]
async fn transaction_full_replacement_shifts_warnings_in_the_first_report() {
    let (_root, mut client, mut problems) = open_transactions().await;
    let uri = client.file_uri(SOURCE);
    client
        .change_file_no_wait(SOURCE, &format!("\n{TRANSACTIONS}"))
        .await;
    problems
        .until(&mut client, "whole buffer", Duration::from_secs(5), |p| {
            p.0[&uri].0 == Some(1)
        })
        .await;
    assert_eq!(
        problems.transaction_ranges(&uri),
        [
            ("AL-NL004", 8, 14, 20),
            ("AL-NL003", 9, 17, 23),
            ("AL-NL003", 10, 8, 14)
        ]
    );
    // A ranged replacement can also contract the entire object to one
    // line, or replace that line without inserting a single newline.
    let compact = TRANSACTIONS
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    for (end, replacement, offset) in [
        (
            (TRANSACTIONS.lines().count() as u32 + 1, 0),
            compact.clone(),
            0,
        ),
        (
            (0, compact.encode_utf16().count() as u32),
            format!("/*x*/ {compact}"),
            6,
        ),
    ] {
        let version = client
            .change_range_no_wait(SOURCE, (0, 0)..end, &replacement)
            .await;
        problems
            .until(&mut client, "compact range", Duration::from_secs(5), |p| {
                p.0[&uri].0 == Some(version)
            })
            .await;
        assert_eq!(
            problems.transaction_ranges(&uri),
            [
                ("AL-NL004", 0, 102 + offset, 108 + offset),
                ("AL-NL003", 0, 121 + offset, 127 + offset),
                ("AL-NL003", 0, 131 + offset, 137 + offset),
            ]
        );
    }
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_warnings_survive_separate_edits_in_one_buffer_replacement() {
    let (root, mut client, mut problems) = open_transactions().await;
    let uri = client.file_uri(SOURCE);
    // The editor sends both changes together, then undoes them. Change one
    // Commit to the local overload during a second whole-buffer replacement.
    let surrounded = format!("// 🦀 before\n{TRANSACTIONS}// after\n");
    let corrected = surrounded
        .replace("        Commit();", "        Commit(1);")
        .replace('\n', "\r\n");
    let reindented = corrected
        .replace("        /* 🦀 */ ", "\t/* 🦀 */ ")
        .replace("50102 Main", "50102   \"MAIN\"")
        .replace("Attempt()", "ATTEMPT( /* no parameters */ )")
        .replace("Entry.Modify()", "Entry.MODIFY()");
    let repaired = reindented.replace("Entry.MODIFY();", "");
    for (version, text, expected) in [
        (
            1,
            surrounded.as_str(),
            vec![
                ("AL-NL004", 8, 14, 20),
                ("AL-NL003", 9, 17, 23),
                ("AL-NL003", 10, 8, 14),
            ],
        ),
        (
            2,
            TRANSACTIONS,
            vec![
                ("AL-NL004", 7, 14, 20),
                ("AL-NL003", 8, 17, 23),
                ("AL-NL003", 9, 8, 14),
            ],
        ),
        (
            3,
            &corrected,
            vec![("AL-NL004", 8, 14, 20), ("AL-NL003", 9, 17, 23)],
        ),
        (
            4,
            &reindented,
            vec![("AL-NL004", 8, 14, 20), ("AL-NL003", 9, 10, 16)],
        ),
        (5, &repaired, vec![]),
    ] {
        client.change_file_no_wait(SOURCE, text).await;
        problems
            .until(
                &mut client,
                "first replacement report",
                Duration::from_secs(5),
                |p| p.0[&uri].0 == Some(version),
            )
            .await;
        assert_eq!(
            problems.transaction_ranges(&uri),
            expected,
            "first report for version {version}"
        );
    }
    assert_eq!(
        fs::read_to_string(root.path().join(SOURCE)).unwrap(),
        TRANSACTIONS
    );
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_reformat_follows_the_called_procedure_across_objects() {
    let main = "codeunit 50102 Main
{
    procedure Start()
    var
        Entry: Record Customer;
    begin
        Entry.Modify();
        Finish();
    end;
    local procedure Finish()
    begin
        Commit();
    end;
}
";
    let other = "codeunit 50103 Other
{
    local procedure Finish()
    begin
        Commit();
    end;
}
";
    let original = format!("{main}{other}");
    let (_root, mut client, mut problems) = open_warnings(&original, 1, 0).await;
    let uri = client.file_uri(SOURCE);
    // The two Commit lines have identical text and neither has a local
    // write. Only Main.Finish has a caller that modified a record.
    let reordered = format!("{other}{main}");
    let version = client
        .change_range_no_wait(
            SOURCE,
            (0, 0)..(original.lines().count() as u32, 0),
            &reordered,
        )
        .await;
    problems
        .until(
            &mut client,
            "reorder objects",
            Duration::from_secs(10),
            |p| p.0[&uri].0 == Some(version),
        )
        .await;
    assert_eq!(problems.transaction_ranges(&uri), [("AL-NL003", 18, 8, 14)]);

    let fixed = format!(
        "// repaired\n{other}{}// end\n",
        main.replace("Commit();", "")
    );
    client.change_file_no_wait(SOURCE, &fixed).await;
    problems
        .until(
            &mut client,
            "remove the called commit",
            Duration::from_secs(10),
            |p| p.0[&uri].0 == Some(version + 1),
        )
        .await;
    assert!(problems.transaction_ranges(&uri).is_empty());
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_subscriber_loses_its_post_write_evidence() {
    use subscribers::{LISTENERS, TABLE_HANDLERS};
    let root = subscribers::project();
    let original = fs::read_to_string(root.path().join(LISTENERS)).unwrap();
    let mut client = LspClient::spawn_zed(
        root.path(),
        json!({"al": {
            "diagnosticsScope": "openFiles", "diagnosticsTrigger": "continuous",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false,
            "nativeLintRules": {"AL-NL003": true}
        }}),
    )
    .await
    .unwrap();
    let uri = client.file_uri(LISTENERS);
    let mut problems = Problems::default();
    let limit = Duration::from_secs(10);
    client.open_file_no_wait(LISTENERS, &original).await;
    let count = TABLE_HANDLERS.len();
    problems
        .until(&mut client, "after event", limit, |p| {
            p.has(&uri, Some(0), "AL-NL003", count)
        })
        .await;
    let (row, line) = original
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("OnAfterModifyEvent"))
        .unwrap();
    let col = line.find("OnAfterModifyEvent").unwrap() as u32;
    let version = client
        .change_range_no_wait(
            LISTENERS,
            (row as u32, col)..(row as u32, col + 18),
            "OnBeforeModifyEvent",
        )
        .await;
    problems
        .until(&mut client, "before event", limit, |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    let first = problems.has(&uri, Some(version), "AL-NL003", count - 1);
    problems
        .until(&mut client, "graph agrees", limit, |p| {
            p.has(&uri, Some(version), "AL-NL003", count - 1)
        })
        .await;
    assert!(first, "the first report still had the post-write warning");
    // Change a second subscription while reformatting the whole file. All
    // eight bodies consist of the same call, so line text alone is ambiguous.
    let changed = original
        .replacen("OnAfterModifyEvent", "OnBeforeModifyEvent", 2)
        .replace("ObjectType::Table, ", "ObjectType::Table,    ");
    client
        .change_file_no_wait(LISTENERS, &format!("// header\n{changed}// footer\n"))
        .await;
    problems
        .until(&mut client, "replace subscriber list", limit, |p| {
            p.0[&uri].0 == Some(version + 1)
        })
        .await;
    let retained: Vec<_> = original
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("Commit();"))
        .skip(2)
        .map(|(row, _)| ("AL-NL003", row as u64 + 1, 8, 14))
        .collect();
    assert_eq!(problems.transaction_ranges(&uri), retained);
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_line_deletion_moves_the_surviving_warning() {
    let (_root, mut client, mut problems) = open_transactions().await;
    let uri = client.file_uri(SOURCE);
    let version = client
        .change_range_no_wait(SOURCE, (8, 0)..(9, 0), "")
        .await;
    problems
        .until(&mut client, "line deletion", Duration::from_secs(5), |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    let commits: Vec<_> = problems.0[&uri]
        .1
        .iter()
        .filter(|d| d["code"] == "AL-NL003")
        .map(|d| &d["range"])
        .collect();
    assert_eq!(
        commits,
        [&json!({"start":{"line":8,"character":8},"end":{"line":8,"character":14}})]
    );
    assert!(problems.has(&uri, Some(version), "AL-NL004", 1));
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_local_overload_replaces_the_builtin() {
    let (_root, mut client, mut problems) = open_transactions().await;
    let uri = client.file_uri(SOURCE);
    let version = client
        .change_range_no_wait(SOURCE, (9, 15)..(9, 15), "1")
        .await;
    problems
        .until(&mut client, "local overload", Duration::from_secs(5), |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    assert!(
        problems.has(&uri, Some(version), "AL-NL003", 1),
        "{problems:?}"
    );
    assert!(problems.0[&uri]
        .1
        .iter()
        .any(|d| d["code"] == "AL-NL003" && d["range"]["start"]["line"] == 8));
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_zero_argument_declaration_shadows_both_calls() {
    let (_root, mut client, mut problems) = open_transactions().await;
    let uri = client.file_uri(SOURCE);
    let start = "    local procedure Commit(".len() as u32;
    let end = start + "Value: Integer".len() as u32;
    let version = client
        .change_range_no_wait(SOURCE, (11, start)..(11, end), "")
        .await;
    problems
        .until(&mut client, "local shadow", Duration::from_secs(5), |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    assert!(problems.has(&uri, Some(version), "AL-NL003", 0));
    assert!(problems.has(&uri, Some(version), "AL-NL004", 1));
    client.shutdown().await;
}

#[tokio::test]
async fn transaction_publisher_change_survives_an_unrelated_subscriber_edit() {
    use subscribers::{ENTRY, LISTENERS, TABLE_HANDLERS};
    let root = subscribers::project();
    let original = fs::read_to_string(root.path().join(LISTENERS)).unwrap();
    let table = fs::read_to_string(root.path().join(ENTRY)).unwrap();
    let mut client = LspClient::spawn_zed(
        root.path(),
        json!({"al": {
            "diagnosticsScope": "project", "diagnosticsTrigger": "continuous",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false,
            "nativeLintRules": {"AL-NL003": true}
        }}),
    )
    .await
    .unwrap();
    let uri = client.file_uri(LISTENERS);
    let mut problems = Problems::default();
    let limit = Duration::from_secs(10);
    client.open_file_no_wait(LISTENERS, &original).await;
    let count = TABLE_HANDLERS.len();
    problems
        .until(&mut client, "initial subscribers", limit, |p| {
            p.has(&uri, Some(0), "AL-NL003", count)
        })
        .await;
    // The file refresh can finish silently if the project already sent its list.
    tokio::time::sleep(Duration::from_secs(2)).await;
    replace(root.path(), ENTRY, &table.replace("50112", "50115"));
    client.files_changed_on_disk(&[(ENTRY, 2)]).await;
    problems
        .until(&mut client, "publisher changed", limit, |p| {
            p.has(&uri, Some(0), "AL-NL003", count - 1)
        })
        .await;
    let version = client
        .change_range_no_wait(LISTENERS, (0, 0)..(0, 0), " ")
        .await;
    problems
        .until(&mut client, "subscriber edited", limit, |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    assert!(
        problems.has(&uri, Some(version), "AL-NL003", count - 1),
        "unexpected subscriber count {}",
        problems.0[&uri]
            .1
            .iter()
            .filter(|d| d["code"] == "AL-NL003")
            .count()
    );
    client.shutdown().await;
}

/// A correction must be visible in the first versioned report, even before
/// the quiet-time call graph refresh. Keep a second commit in the same file.
#[tokio::test]
async fn unsaved_transaction_correction_reaches_the_first_report() {
    let (root, mut client, mut problems) = open_transactions().await;
    let original = TRANSACTIONS;
    let uri = client.file_uri(SOURCE);
    let limit = Duration::from_secs(10);
    let col = "        /* 🦀 */ ".encode_utf16().count() as u32;
    let start = Instant::now();
    let version = client
        .change_range_no_wait(SOURCE, (8, col)..(8, col + 9), "")
        .await;
    problems
        .until(&mut client, "first edited report", limit, |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    let first = start.elapsed();
    let correct = |p: &Problems| {
        p.has(&uri, Some(version), "AL-NL003", 1)
            && p.has(&uri, Some(version), "AL-NL004", 1)
            && p.0[&uri]
                .1
                .iter()
                .any(|d| d["code"] == "AL-NL003" && d["range"]["start"]["line"] == 9)
    };
    let prompt = correct(&problems);
    problems
        .until(&mut client, "corrected warnings", limit, correct)
        .await;
    eprintln!("first report {first:?}, corrected {:?}", start.elapsed());
    assert!(prompt, "the first report still showed a deleted Commit()");

    // Removing the write also invalidates the still-present second Commit.
    let version = client
        .change_range_no_wait(SOURCE, (7, 8)..(7, 23), "")
        .await;
    problems
        .until(&mut client, "write removed", limit, |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    for code in ["AL-NL003", "AL-NL004"] {
        assert!(problems.has(&uri, Some(version), code, 0), "{problems:?}");
    }

    // Undo without saving. The delayed analysis must still restore both rules.
    client.change_file_no_wait(SOURCE, original).await;
    problems
        .until(&mut client, "unsaved undo", limit, |p| {
            p.has(&uri, Some(version + 1), "AL-NL003", 2)
                && p.has(&uri, Some(version + 1), "AL-NL004", 1)
        })
        .await;
    assert_eq!(
        fs::read_to_string(root.path().join(SOURCE)).unwrap(),
        original
    );
    client.shutdown().await;
}

#[tokio::test]
async fn subscriber_commit_warnings_follow_edits_undo_and_the_unopened_table() {
    use subscribers::{ENTRY, LISTENERS, TABLE_HANDLERS};
    let root = subscribers::project();
    let original = fs::read_to_string(root.path().join(LISTENERS)).unwrap();
    let table = fs::read_to_string(root.path().join(ENTRY)).unwrap();
    let mut client = LspClient::spawn_zed(
        root.path(),
        json!({"al": {
            "diagnosticsScope": "project", "diagnosticsTrigger": "onSave",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false,
            "nativeLintRules": {"AL-NL003": true}
        }}),
    )
    .await
    .unwrap();
    let uri = client.file_uri(LISTENERS);
    let mut problems = Problems::default();
    assert_eq!(client.open_file_no_wait(LISTENERS, &original).await, 0);
    let lines: Vec<_> = original
        .lines()
        .enumerate()
        .filter_map(|(i, line)| line.contains("Commit();").then_some(i as u64))
        .collect();
    assert_eq!(lines.len(), TABLE_HANDLERS.len());
    let expected = |p: &Problems, version, positions: &[u64]| {
        if !p.has(&uri, Some(version), "AL-NL003", positions.len()) {
            return false;
        }
        let mut actual: Vec<_> = p.0[&uri]
            .1
            .iter()
            .filter(|item| item["code"] == "AL-NL003")
            .map(|item| item["range"]["start"]["line"].as_u64().unwrap())
            .collect();
        actual.sort_unstable();
        actual == positions
    };
    problems
        .until(
            &mut client,
            "all subscription spellings",
            Duration::from_secs(30),
            |p| expected(p, 0, &lines),
        )
        .await;
    let lenses = client.code_lens(LISTENERS).await;
    let handles = |label: &str| {
        lenses
            .iter()
            .filter_map(|lens| lens["command"]["title"].as_str())
            .filter(|title| title.starts_with("Handles ") && title.ends_with(label))
            .count()
    };
    assert_eq!(handles(".OnAfterModifyEvent"), lines.len(), "{lenses:#?}");
    assert_eq!(handles(".On Year's End"), 4, "{lenses:#?}");
    assert_eq!(handles(".OnDeliveryPlanned"), 1, "{lenses:#?}");

    // Remove just the first Commit and save, then undo. A count alone
    // would miss diagnostics left attached to the wrong procedure.
    let limit = Duration::from_secs(5);
    let line = lines[0] as u32;
    for (version, end, insert, text, positions) in [
        (
            1,
            17,
            "",
            original.replacen("Commit();", "", 1),
            &lines[1..],
        ),
        (2, 8, "Commit();", original.clone(), &lines[..]),
    ] {
        assert_eq!(
            client
                .change_range_no_wait(LISTENERS, (line, 8)..(line, end), insert)
                .await,
            version
        );
        replace(root.path(), LISTENERS, &text);
        client.notify_saved(LISTENERS).await;
        problems
            .until(&mut client, "saved subscriber edit", limit, |p| {
                expected(p, version, positions)
            })
            .await;
    }

    // Change the unopened publisher's ID. Only the bare-ID subscription loses
    // its edge. Restore it without touching the active document again.
    let without_id: Vec<_> = lines.iter().copied().filter(|&n| n != lines[1]).collect();
    for (text, positions) in [
        (table.replace("50112", "50115"), &without_id),
        (table, &lines),
    ] {
        replace(root.path(), ENTRY, &text);
        client.files_changed_on_disk(&[(ENTRY, 2)]).await;
        problems
            .until(&mut client, "closed publisher changed", limit, |p| {
                expected(p, 2, positions)
            })
            .await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn save_and_watched_files_refresh_syntax_without_the_compiler() {
    let root = project();
    let other = CLEAN.replace("50102 Main", "50103 Other");
    let broken = other.replace("43)", "");
    replace(root.path(), SOURCE, CLEAN);
    replace(root.path(), OTHER, &broken);
    let mut client = LspClient::spawn_zed(
        root.path(),
        json!({"al": {
            "diagnosticsScope": "project", "diagnosticsTrigger": "onSave",
            "enableCodeAnalysis": false, "backgroundCodeAnalysis": false
        }}),
    )
    .await
    .unwrap();
    let active = client.file_uri(SOURCE);
    let closed = client.file_uri(OTHER);
    let mut problems = Problems::default();
    assert_eq!(client.open_file_no_wait(SOURCE, CLEAN).await, 0);
    problems
        .until(
            &mut client,
            "unopened syntax error",
            Duration::from_secs(30),
            |p| p.has(&closed, None, "syntax", 1) && p.has(&active, Some(0), "syntax", 0),
        )
        .await;

    // The initial preview can precede the completed index. Exercise more
    // than one undo after it settles, outside those startup publications.
    assert!(!client.workspace_symbol("Other").await.is_empty());
    // A disk change must not wait for the five-second typing timer.
    let limit = Duration::from_secs(4);
    for (text, count) in [(&other, 0), (&broken, 1), (&other, 0), (&broken, 1)] {
        replace(root.path(), OTHER, text);
        client.files_changed_on_disk(&[(OTHER, 2)]).await;
        problems
            .until(&mut client, "external edit", limit, |p| {
                p.has(&closed, None, "syntax", count)
            })
            .await;
    }
    for (end, insert, text, version, count) in [
        (16, "", CLEAN.replace("43)", ""), 1, 1),
        (13, "43)", CLEAN.to_owned(), 2, 0),
    ] {
        assert_eq!(
            client
                .change_range_no_wait(SOURCE, (4, 13)..(4, end), insert)
                .await,
            version
        );
        replace(root.path(), SOURCE, &text);
        client.notify_saved(SOURCE).await;
        problems
            .until(&mut client, "saved edit", limit, |p| {
                p.has(&active, Some(version), "syntax", count)
            })
            .await;
        assert!(problems.has(&closed, None, "syntax", 1));
    }
    fs::remove_file(root.path().join(OTHER)).unwrap();
    client.files_changed_on_disk(&[(OTHER, 3)]).await;
    problems
        .until(&mut client, "deleted file", limit, |p| {
            p.has(&closed, None, "syntax", 0)
        })
        .await;
    client.close_file(SOURCE).await;
    assert_eq!(client.open_file_no_wait(SOURCE, CLEAN).await, 0);
    problems
        .until(&mut client, "reopened", limit, |p| {
            p.has(&active, Some(0), "syntax", 0)
        })
        .await;
    client.shutdown().await;
}

async fn compiler_client(root: &Path, trigger: &str) -> LspClient {
    let packages = std::env::var_os("AL_PACKAGE_CACHE_PATH").expect("AL_PACKAGE_CACHE_PATH");
    assert!(Path::new(&packages).is_dir());
    let dll = std::env::var_os("AL_TOOL_PATH").expect("AL_TOOL_PATH");
    assert!(Path::new(&dll)
        .join("Microsoft.Dynamics.Nav.CodeAnalysis.dll")
        .is_file());
    LspClient::spawn_zed(
        root,
        json!({"al": {
            "packageCachePath": Path::new(&packages), "diagnosticsScope": "project",
            "diagnosticsTrigger": trigger, "enableCodeAnalysis": true,
            "backgroundCodeAnalysis": true, "codeAnalyzers": []
        }}),
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and a semantic al-lsp"]
async fn first_report_after_repair_keeps_only_the_unrelated_compiler_error() {
    let root = project();
    let clean = CLEAN
        .replace("exit(43);", "MissingMethod();\n        /* 🐦 */ exit(43);")
        .replace('\n', "\r\n");
    let disk = format!(
        "// 📦\n{}",
        clean
            .replace("exit(43);", "exit('broken');")
            .replace("\r\n", "\n")
    );
    replace(root.path(), SOURCE, &disk);
    let mut client = compiler_client(root.path(), "continuous").await;
    let uri = client.file_uri(SOURCE);
    let mut problems = Problems::default();
    let limit = Duration::from_secs(30);
    let unchanged = |items: &[Value], line: u32, col: u32| {
        let errors: Vec<_> = items.iter().filter(|d| d["severity"] == 1).collect();
        assert_eq!(errors.len(), 1, "{items:#?}");
        let d = errors[0];
        assert_eq!(d["source"], "al-analyzer");
        assert_eq!(d["code"], "AL0118");
        assert!(d["message"].as_str().unwrap().contains("MissingMethod"));
        assert_eq!(
            d["range"],
            json!({
                "start": {"line": line, "character": col},
                "end": {"line": line, "character": col + 13}
            })
        );
    };
    problems
        .until(
            &mut client,
            "initial disk report",
            Duration::from_secs(90),
            |p| p.compiler_reports(&uri, 0) && p.has(&uri, None, "AL0122", 1),
        )
        .await;
    // Restoring the working copy removes the header, normalizes line endings
    // and fixes the return value before the first versioned publication.
    assert_eq!(client.open_file_no_wait(SOURCE, &clean).await, 0);
    problems
        .until(&mut client, "first restored report", limit, |p| {
            p.0[&uri].0 == Some(0)
        })
        .await;
    unchanged(&problems.0[&uri].1, 4, 8);

    // Wait for the real compiler before each undo. Check the very first
    // new report, even when the next compiler pass would hide a stale range.
    for (line, start, original, bad, expected, column) in [
        (5, 22, "43)", "'text')", "AL0122", 22),
        (5, 22, "43)", "UnknownValue)", "AL0118", 22),
        (5, 22, "43)", "", "AL0224", 22),
        (5, 22, "43)", "43", "AL0104", 24),
        (4, 23, ";", "", "AL0111", 17),
    ] {
        let span = |s: &str| (line, start)..(line, start + s.encode_utf16().count() as u32);
        let v = client
            .change_range_no_wait(SOURCE, span(original), bad)
            .await;
        let is_error = |d: &Value| {
            d["code"] == expected
                && d["range"]["start"] == json!({ "line": 5, "character": column })
        };
        problems
            .until(&mut client, expected, limit, |p| {
                p.0.get(&uri).is_some_and(|(seen, ds)| {
                    *seen == Some(v)
                        && ds
                            .iter()
                            .any(|d| d["source"] == "al-analyzer" && is_error(d))
                })
            })
            .await;
        let errors = &problems.0[&uri].1;
        assert_eq!(
            errors.iter().filter(|d| is_error(d)).count(),
            1,
            "{errors:#?}"
        );
        let fixed = client
            .change_range_no_wait(SOURCE, span(bad), original)
            .await;
        problems
            .until(&mut client, "first report after undo", limit, |p| {
                p.0[&uri].0 == Some(fixed)
            })
            .await;
        unchanged(&problems.0[&uri].1, 4, 8);
    }

    let shifted = format!(
        "// 📦\r\n{}",
        clean.replace("MissingMethod", "/* 🍒 */ MissingMethod")
    );
    let version = problems.0[&uri].0.unwrap() + 1;
    client.change_file_no_wait(SOURCE, &shifted).await;
    problems
        .until(&mut client, "shifted compiler finding", limit, |p| {
            p.0[&uri].0 == Some(version)
        })
        .await;
    unchanged(&problems.0[&uri].1, 5, 17);
    assert_eq!(fs::read_to_string(root.path().join(SOURCE)).unwrap(), disk);
    client.shutdown().await;
}

#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and a semantic al-lsp"]
async fn save_all_breaks_then_repairs_every_reference_in_an_unopened_file() {
    let root = project();
    let providers: Vec<_> = (0..6)
        .map(|i| {
            let file = format!("src/#1 Été/Billing{i}.Codeunit.al");
            let text = CLEAN.replace("50102 Main", &format!("{} Billing{i}", 50100 + i));
            replace(root.path(), &file, &text);
            (file, text)
        })
        .collect();
    let mut consumer =
        String::from("codeunit 50110 Totals\n{\n    procedure Total() Sum: Integer\n    var\n");
    for i in 0..providers.len() {
        consumer.push_str(&format!("        Api{i}: Codeunit Billing{i};\n"));
    }
    consumer.push_str("    begin\n");
    for i in 0..providers.len() {
        consumer.push_str(&format!("        Sum += Api{i}.Amount();\n"));
    }
    consumer.push_str("        MissingMethod();\n    end;\n}\n");
    replace(root.path(), OTHER, &consumer);
    let references: Vec<_> = consumer
        .lines()
        .enumerate()
        .filter_map(|(line, text)| {
            let offset = text.find("Amount()")?;
            let column = text[..offset].encode_utf16().count();
            Some(json!({
                "start": {"line": line, "character":column},
                "end": {"line": line, "character":column + "Amount".len()}
            }))
        })
        .collect();
    assert_eq!(references.len(), providers.len());
    let mut client = compiler_client(root.path(), "onSave").await;
    let closed = client.file_uri(OTHER);
    let mut active = Vec::new();
    for (file, text) in &providers {
        assert_eq!(client.open_file_no_wait(file, text).await, 0);
        active.push(client.file_uri(file));
    }
    let mut problems = Problems::default();
    let limit = Duration::from_secs(90);
    problems
        .until(&mut client, "first project pass", limit, |p| {
            p.compiler_reports(&closed, 0)
                && active.iter().all(|uri| p.has(uri, Some(0), "syntax", 0))
        })
        .await;

    for (version, old, new, count) in [(1, "Amount", "Fee", 6), (2, "Fee", "Amount", 0)] {
        for (file, text) in &providers {
            let column = 14;
            let actual = client
                .change_range_no_wait(file, (2, column)..(2, column + old.len() as u32), new)
                .await;
            assert_eq!(actual, version);
            replace(root.path(), file, &text.replace("Amount", new));
            client.notify_saved(file).await;
        }
        let last = &providers.last().unwrap().0;
        let outline = client.document_symbols(last).await;
        assert!(
            outline
                .iter()
                .flat_map(|o| o["children"].as_array().into_iter().flatten())
                .any(|child| child["name"] == new),
            "{outline:?}"
        );
        problems
            .until(&mut client, "Save All", limit, |p| {
                p.compiler_reports(&closed, count)
                    && active
                        .iter()
                        .all(|uri| p.has(uri, Some(version), "syntax", 0))
            })
            .await;
        if count > 0 {
            let diagnostics = &problems.0[&closed].1;
            for range in &references {
                assert!(
                    diagnostics
                        .iter()
                        .any(|item| item["code"] == "AL0132" && &item["range"] == range),
                    "missing error on {range}: {diagnostics:?}"
                );
            }
        }
    }
    client.shutdown().await;
}

/// No file watcher and no didSave: only al.reindex can tell the server
/// that a closed provider changed. A later reindex must use the open tab.
#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and a semantic al-lsp"]
async fn reindex_rechecks_closed_callers_against_disk_then_dirty_text() {
    let root = project();
    let source = CLEAN.replace('\n', "\r\n");
    let broken = source.replace("Amount", "Fee");
    replace(root.path(), SOURCE, &source);
    let caller = r#"codeunit 50110 Caller
{
    procedure Total(): Integer
    var
        Api: Codeunit Main;
    begin
        MissingMethod();
        exit(Api.Amount());
    end;
}
"#;
    replace(root.path(), OTHER, &caller.replace('\n', "\r\n"));
    let mut client = compiler_client(root.path(), "onSave").await;
    let closed = client.file_uri(OTHER);
    let mut problems = Problems::default();
    let limit = Duration::from_secs(60);
    problems
        .until(&mut client, "initial project", limit, |p| {
            p.compiler_reports(&closed, 0)
        })
        .await;

    replace(root.path(), SOURCE, &broken);
    for (step, missing) in [("disk change", 1), ("unsaved repair", 0)] {
        if missing == 0 {
            assert_eq!(client.open_file_no_wait(SOURCE, &broken).await, 0);
            assert_eq!(
                client
                    .change_range_no_wait(SOURCE, (2, 14)..(2, 17), "Amount")
                    .await,
                1
            );
        }
        let result = client
            .execute_command_answering_requests("al.reindex", json!([]))
            .await
            .unwrap();
        assert!(result.is_null());
        problems
            .until(&mut client, step, Duration::from_secs(30), |p| {
                assert!(
                    p.has(&closed, None, "AL0118", 1),
                    "lost unrelated error: {p:?}"
                );
                p.compiler_reports(&closed, missing)
            })
            .await;
        if missing == 1 {
            let expected = json!({
                "start": {"line": 7, "character": 17},
                "end": {"line": 7, "character": 23}
            });
            assert!(problems.0[&closed]
                .1
                .iter()
                .any(|item| item["code"] == "AL0132" && item["range"] == expected));
        }
        assert_eq!(
            fs::read_to_string(root.path().join(SOURCE)).unwrap(),
            broken
        );
    }
    client.shutdown().await;
}

/// Zed can restore an unsaved buffer at version zero after other tabs and
/// their diagnostics are already visible. No didChange or didSave follows.
#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and a semantic al-lsp"]
async fn restoring_and_discarding_a_dirty_tab_rechecks_unopened_callers() {
    let root = project();
    replace(root.path(), SOURCE, CLEAN);
    replace(
        root.path(),
        OTHER,
        "codeunit 50110 Totals\n{
    procedure Total(): Integer
    var
        Api: Codeunit Main;
    begin
        MissingMethod();
        exit(Api.Amount());
    end;
}\n",
    );
    let mut client = compiler_client(root.path(), "continuous").await;
    let mut problems = Problems::default();
    let caller = client.file_uri(OTHER);
    problems
        .until(&mut client, "disk", Duration::from_secs(90), |p| {
            p.compiler_reports(&caller, 0)
        })
        .await;

    let restored = CLEAN.replace("Amount()", "Price()");
    assert_eq!(client.open_file_no_wait(SOURCE, &restored).await, 0);
    let tab = client.file_uri(SOURCE);
    problems
        .until(&mut client, "restore", Duration::from_secs(15), |p| {
            assert!(p.has(&caller, None, "AL0118", 1), "{p:?}");
            p.has(&tab, Some(0), "syntax", 0) && p.compiler_reports(&caller, 1)
        })
        .await;
    assert!(
        problems.0[&caller].1.iter().any(|d| {
            d["code"] == "AL0132"
                && d["message"].as_str().unwrap().contains("Amount")
                && d["range"]
                    == json!({
                        "start": {"line": 7, "character": 17},
                        "end": {"line": 7, "character": 23}
                    })
        }),
        "{problems:?}"
    );
    client.close_file(SOURCE).await;
    problems
        .until(&mut client, "discard", Duration::from_secs(15), |p| {
            assert!(p.has(&caller, None, "AL0118", 1), "{p:?}");
            p.compiler_reports(&caller, 0)
        })
        .await;
    assert_eq!(fs::read_to_string(root.path().join(SOURCE)).unwrap(), CLEAN);
    client.shutdown().await;
}

/// A renamed public procedure must invalidate its callers before the developer
/// saves or opens those files. Keep an independent error visible throughout.
#[tokio::test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH and a semantic al-lsp"]
async fn unsaved_public_method_rename_and_undo_update_unopened_callers() {
    let root = project();
    let source = CLEAN.replace('\n', "\r\n");
    replace(root.path(), SOURCE, &source);
    let callers = [
        OTHER,
        "src/#1 Été/Second.Codeunit.al",
        "src/#1 Été/Third.Codeunit.al",
    ];
    let before = "        /* 📦 */ exit(Api.";
    let start = before.encode_utf16().count();
    let expected = json!({
        "start": {"line": 7, "character": start},
        "end": {"line": 7, "character": start + "Amount".len()}
    });
    for (index, path) in callers.iter().enumerate() {
        let text = format!(
            "codeunit {} Caller{index}\n{{\n    procedure Total(): Integer\n    var\n        Api: Codeunit Main;\n    begin\n        MissingMethod();\n{before}Amount());\n    end;\n}}\n",
            50110 + index
        );
        replace(root.path(), path, &text.replace('\n', "\r\n"));
    }
    let mut client = compiler_client(root.path(), "continuous").await;
    let closed = callers.map(|file| client.file_uri(file));
    let active = client.file_uri(SOURCE);
    assert_eq!(client.open_file_no_wait(SOURCE, &source).await, 0);
    let mut problems = Problems::default();
    problems
        .until(
            &mut client,
            "first compiler pass",
            Duration::from_secs(90),
            |p| {
                closed.iter().all(|uri| p.compiler_reports(uri, 0))
                    && p.has(&active, Some(0), "syntax", 0)
            },
        )
        .await;
    // Type the replacement in a burst, edit the implementation as well,
    // and finally undo only the public rename. No disk or save notifications.
    for (old, new, version, count) in [("Amount", "Fee", 4, 1), ("Fee", "Amount", 11, 0)] {
        for (i, letter) in new.char_indices() {
            let column = 14 + i as u32;
            let end = if i == 0 {
                column + old.len() as u32
            } else {
                column
            };
            client
                .change_range_no_wait(SOURCE, (2, column)..(2, end), &letter.to_string())
                .await;
        }
        let value = if count == 1 { "44" } else { "45" };
        assert_eq!(
            client
                .change_range_no_wait(SOURCE, (4, 13)..(4, 15), value)
                .await,
            version
        );
        problems
            .until(&mut client, new, Duration::from_secs(30), |p| {
                for uri in &closed {
                    assert!(p.has(uri, None, "AL0118", 1), "lost unrelated error: {p:?}");
                }
                p.has(&active, Some(version), "syntax", 0)
                    && closed.iter().all(|uri| p.compiler_reports(uri, count))
            })
            .await;
        if count == 1 {
            for uri in &closed {
                let diagnostics = &problems.0[uri].1;
                assert!(
                    diagnostics.iter().any(|item| item["code"] == "AL0132"
                        && item["range"] == expected
                        && item["message"].as_str().unwrap().contains("Amount")),
                    "{diagnostics:?}"
                );
            }
        }
        assert_eq!(
            fs::read_to_string(root.path().join(SOURCE)).unwrap(),
            source
        );
    }
    client.shutdown().await;
}
