//! Binary LSP latency smoke test against the checked-in AL fixture.
//!
//! This is intentionally an always-on hang/regression guard, not a shared-host
//! microbenchmark or a cross-machine SLA. Criterion owns deterministic timing
//! reports for parser, symbol/index, completion, impact, event, and memory hot
//! paths. The previous file was permanently ignored and named files from an
//! unavailable private project, so it produced no CI or release evidence.

use al_test_harness::{
    completion_labels, definition_start_line, definition_uri, hover_content, semantic_token_data,
    sig_label, symbol_names, test_project_dir, LspClient,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const ITERATIONS: usize = 7;

/// Hang detection, not a latency SLA. The file's own header says this suite is
/// a hang and regression guard rather than a microbenchmark, and 250 ms on a
/// loaded CI runner or a developer machine building in parallel is a flake, not
/// a regression. Criterion owns the timing reports. Set AL_PERF_MAX_MEDIAN_MS
/// on a controlled host to enforce a tighter budget.
const DEFAULT_MAX_MEDIAN: Duration = Duration::from_secs(5);

fn max_median() -> Duration {
    std::env::var("AL_PERF_MAX_MEDIAN_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map_or(DEFAULT_MAX_MEDIAN, Duration::from_millis)
}

fn fixture(path: &str) -> String {
    let absolute = test_project_dir().join(path);
    std::fs::read_to_string(&absolute)
        .unwrap_or_else(|error| panic!("fixture {} must be readable: {error}", absolute.display()))
}

fn position(source: &str, needle: &str, within: &str) -> (u32, u32) {
    for (line_index, line) in source.lines().enumerate() {
        if let Some(start) = line.find(needle) {
            let within = needle
                .find(within)
                .unwrap_or_else(|| panic!("{within:?} is not inside {needle:?}"));
            return (
                u32::try_from(line_index).expect("fixture line fits u32"),
                u32::try_from(line[..start + within].encode_utf16().count())
                    .expect("fixture column fits u32"),
            );
        }
    }
    panic!("fixture does not contain {needle:?}");
}

fn median(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[test]
fn cursor_after_unicode_uses_editor_columns() {
    let source = "begin\nMessage('🍏é'); Route(true, D);";
    let (line, column) = position(source, "Route(true, D)", "D");
    assert_eq!((line, column), (1, 28));
}

#[test]
#[should_panic(expected = "is not inside")]
fn cursor_must_belong_to_the_selected_expression() {
    position("Route(true, D); Message('late');", "Route(true, D)", "late");
}

fn check_budget(label: &str, samples: &mut [Duration]) {
    let measured = median(samples);
    eprintln!("{label} median={measured:?} samples={samples:?}");
    let budget = max_median();
    assert!(
        measured < budget,
        "{label} median {measured:?} exceeded the {budget:?} hang-detection budget"
    );
}

macro_rules! measure {
    ($label:literal, $operation:block) => {{
        $operation
        let mut samples = Vec::with_capacity(ITERATIONS);
        for _ in 0..ITERATIONS {
            let started = Instant::now();
            $operation
            samples.push(started.elapsed());
        }
        check_budget($label, &mut samples);
    }};
}

#[tokio::test]
async fn checked_in_fixture_lsp_queries_complete_within_binary_smoke_budget() {
    let mut client = LspClient::spawn_zed(test_project_dir(), Value::Null)
        .await
        .expect("start al-lsp");

    let table_path = "src/WorkOrderStaging.Table.al";
    let helper_path = "src/WorkOrderHelper.Codeunit.al";
    let page_path = "src/WorkOrderStagingList.Page.al";
    let table = fixture(table_path);
    let helper = fixture(helper_path);
    let page = fixture(page_path);
    for (path, text) in [
        (table_path, &table),
        (helper_path, &helper),
        (page_path, &page),
    ] {
        assert_eq!(client.open_file_no_wait(path, text).await, 0);
    }
    assert!(!client.workspace_symbol("PrecheckRecord").await.is_empty());

    let (hover_line, hover_column) =
        position(&helper, "procedure PrecheckRecord", "PrecheckRecord");
    measure!("hover", {
        let info = client
            .hover(helper_path, hover_line, hover_column + 2)
            .await
            .unwrap();
        assert!(
            hover_content(&info)
                .unwrap()
                .contains(r#"PrecheckRecord(var Staging: Record "Work Order Staging"): Boolean"#),
            "{info}"
        );
    });

    let (completion_line, completion_column) =
        position(&page, "this.ProcessReport.SetAction", "ProcessReport");
    measure!("completion", {
        let menu = client
            .completion(page_path, completion_line, completion_column)
            .await;
        let names = completion_labels(&menu);
        assert!(
            names.contains(&"ProcessReport") && names.contains(&"ActionType"),
            "{names:?}"
        );
        assert!(
            !names.contains(&"PrecheckRecord"),
            "leaked another object's members: {names:?}"
        );
    });

    let (definition_line, definition_column) = position(
        &helper,
        "Staging: Record \"Work Order Staging\"",
        "Work Order Staging",
    );
    let table_uri = client.file_uri(table_path);
    let (table_line, _) = position(&table, r#"table 50130 "Work Order Staging""#, "table");
    measure!("definition", {
        let target = client
            .definition(helper_path, definition_line, definition_column + 2)
            .await
            .unwrap();
        // The captured Zed capabilities opt into LocationLink[].
        assert_eq!(target[0]["targetUri"], table_uri);
        assert_eq!(definition_uri(&target), Some(table_uri.as_str()));
        assert_eq!(definition_start_line(&target), Some(table_line));
    });

    measure!("document symbols", {
        let outline = client.document_symbols(table_path).await;
        let names = symbol_names(&outline);
        for name in [
            "Work Order Staging",
            "Description",
            "Journal Data",
            "Amount",
        ] {
            assert!(names.contains(&name), "missing {name} from {names:?}");
        }
    });

    let (line, column) = position(&page, "ProcessReport: Report", "ProcessReport");
    measure!("semantic tokens", {
        let result = client.semantic_tokens(page_path).await.unwrap();
        let (mut row, mut col) = (0, 0);
        assert!(
            semantic_token_data(&result)
                .iter()
                .any(|&[dy, dx, len, _, _]| {
                    row += dy;
                    col = if dy == 0 { col + dx } else { dx };
                    (row, col, len) == (line, column, "ProcessReport".len() as u32)
                }),
            "missing token on the report variable"
        );
    });

    client.shutdown().await;
}

#[tokio::test]
async fn edit_to_menu_accept_to_definition_and_undo_to_signature() {
    const FILE: &str = "Delivery.Codeunit.al";
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("app.json"),
        include_str!("../editor-e2e/arguments/app.json"),
    )
    .unwrap();
    let original = include_str!("../editor-e2e/arguments/src/Delivery.Codeunit.al");
    // Keep the edited call well past the start of the file. A short test
    // never exercises scans of all the procedures preceding the caret.
    let mut preceding = String::new();
    for n in 0..200 {
        use std::fmt::Write;
        writeln!(
            preceding,
            "    local procedure Line{n}(): Integer\n    begin\n        exit({n});\n    end;\n"
        )
        .unwrap();
    }
    let source = original
        .replace(
            "    procedure VerifyDelivery()",
            &(preceding + "    procedure VerifyDelivery()"),
        )
        .replace(
            "Route(Cust, InvoiceReady);",
            "Message('Café 🍏'); Route(Cust, DelOld);",
        );
    std::fs::write(project.path().join(FILE), &source).unwrap();
    let mut client = LspClient::spawn_zed(
        project.path(),
        json!({"al": {
            "enableCodeAnalysis": false, "diagnosticsTrigger": "onSave"
        }}),
    )
    .await
    .unwrap();
    let uri = client.file_uri(FILE);
    assert_eq!(client.open_file_no_wait(FILE, &source).await, 0);
    let (line, first) = position(&source, "Route(Cust, DelOld)", "Cust");
    let (_, start) = position(&source, "Route(Cust, DelOld)", "DelOld");
    let columns = |left, right| (line, left)..(line, right);
    let mut menus = Vec::new();
    let mut jumps = Vec::new();
    let mut hints = Vec::new();
    for i in 0..ITERATIONS {
        // Both first arguments have four columns. Keep the second argument
        // unchanged so the wrong cache key gives a plausible, stale menu.
        let (receiver, wanted, excluded, param) = if i % 2 == 0 {
            ("true", "DeliveryDate", "DeliveryAllowed", "Due: Date")
        } else {
            (
                "Cust",
                "DeliveryAllowed",
                "DeliveryDate",
                "Allowed: Boolean",
            )
        };
        let t = Instant::now();
        client
            .change_range_no_wait(FILE, columns(first, first + 4), receiver)
            .await;
        let menu = client.completion(FILE, line, start + 3).await;
        menus.push(t.elapsed());
        let labels = completion_labels(&menu);
        assert!(
            !labels.contains(&excluded),
            "stale menu after {receiver}: {labels:?}"
        );
        let choice = menu
            .iter()
            .find(|item| item["label"] == wanted)
            .unwrap_or_else(|| panic!("missing {wanted} after {receiver}: {labels:?}"));
        let edit = &choice["textEdit"];
        assert_eq!(
            edit["range"],
            json!({
                "start":{"line":line,"character":start},
                "end":{"line":line,"character":start+6}
            })
        );
        assert_eq!(edit["newText"], wanted);
        let accepted = edit["newText"].as_str().unwrap();

        let t = Instant::now();
        client
            .change_range_no_wait(FILE, columns(start, start + 6), accepted)
            .await;
        let target = client.definition(FILE, line, start + 2).await.unwrap();
        jumps.push(t.elapsed());
        let (declaration, _) = position(&source, &format!("{wanted}:"), wanted);
        assert_eq!(definition_uri(&target), Some(uri.as_str()), "{target}");
        assert_eq!(
            definition_start_line(&target),
            Some(declaration),
            "{target}"
        );

        let t = Instant::now();
        client
            .change_range_no_wait(
                FILE,
                columns(start, start + accepted.encode_utf16().count() as u32),
                "DelOld",
            )
            .await;
        let help = client.signature_help(FILE, line, start + 3).await.unwrap();
        hints.push(t.elapsed());
        assert_eq!(help["activeParameter"], 1);
        assert!(sig_label(&help).unwrap().contains(param), "{help}");
    }
    check_budget("edit to filtered menu", &mut menus);
    check_budget("accept to definition", &mut jumps);
    check_budget("undo to signature", &mut hints);
    assert_eq!(
        std::fs::read_to_string(project.path().join(FILE)).unwrap(),
        source
    );
    client.shutdown().await;
}
