//! Counts how the native runtime handles every test of a set of AL projects:
//! routed to Business Central, run locally with a verdict (pass or fail), or
//! run locally and reported as not run (the runtime hit a construct with no
//! recorded server result).
//!
//! Ignored by default. Run it with the project folders in `AL_LOCAL_SHARE_DIRS`,
//! one project per entry, separated by `;`. An entry may list several folders
//! joined by `+` (a test app and the app it tests):
//!
//! ```text
//! AL_LOCAL_SHARE_DIRS="/path/test+/path/app;/other/test" \
//!     cargo test -p al-test --test local_share -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use al_analysis::queries::tests::discover_tests;
use al_runtime::interpreter::value::UNSUPPORTED_PREFIX;
use al_test::backends::interp::InterpMode;
use al_test::router::{classify_all, RoutingDecision};
use al_test::session::{RunOptions, TestEvent, TestId, TestSession};
use al_test::{TestSelection, TestStatus};
use al_workspace::Workspace;
use tokio::sync::mpsc;

fn al_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == ".alpackages") {
                continue;
            }
            al_files(&path, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
        {
            out.push(path);
        }
    }
}

#[derive(Default, Debug)]
struct Counts {
    tests: usize,
    routed: usize,
    local: usize,
    passed: usize,
    failed: usize,
    not_run: usize,
}

async fn measure(folders: &[&str]) -> (Counts, Vec<String>, Vec<String>) {
    let workspace = Workspace::new();
    let mut files = Vec::new();
    for folder in folders {
        al_files(Path::new(folder), &mut files);
    }
    for file in files {
        if let Ok(text) = std::fs::read_to_string(&file) {
            workspace.file_index.add_file(file, text);
        }
    }
    let workspace = Arc::new(workspace);
    let classified = classify_all(&workspace).expect("classify");
    let mut counts = Counts {
        tests: classified.len(),
        ..Counts::default()
    };
    let mut local = Vec::new();
    let mut routed_reasons = Vec::new();
    for result in &classified {
        if result.decision == RoutingDecision::LiveBc {
            counts.routed += 1;
            if let Some(reason) = result.reasons.first() {
                routed_reasons.push(reason.message.clone());
            }
        } else {
            local.push(TestId {
                codeunit_id: result.codeunit_id,
                codeunit_name: result.codeunit_name.clone(),
                method_name: Some(result.method_name.clone()),
            });
        }
    }
    counts.local = local.len();
    let session = InterpMode::with_records(workspace.clone());
    let (tx, mut rx) = mpsc::channel(100_000);
    let options = RunOptions {
        timeout_ms: Some(30_000),
        ..RunOptions::default()
    };
    let discovered: Vec<_> = discover_tests(&workspace)
        .expect("discover")
        .into_iter()
        .map(Arc::new)
        .collect();
    let selection = TestSelection::resolve(&local, &discovered, None).expect("selection");
    session.run(selection, options, tx).await.expect("run");
    let mut reasons = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let TestEvent::CaseResult { result, .. } = event {
            let gap = result
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with(UNSUPPORTED_PREFIX));
            match result.status {
                _ if gap => {
                    counts.not_run += 1;
                    reasons.push(result.error.unwrap_or_default());
                }
                TestStatus::Skip => {
                    counts.not_run += 1;
                    reasons.push(result.error.unwrap_or_default());
                }
                TestStatus::Pass => counts.passed += 1,
                TestStatus::Fail => counts.failed += 1,
            }
        }
    }
    (counts, reasons, routed_reasons)
}

#[tokio::test]
#[ignore = "measures the projects named in AL_LOCAL_SHARE_DIRS"]
async fn local_share_of_the_named_projects() {
    let Ok(dirs) = std::env::var("AL_LOCAL_SHARE_DIRS") else {
        eprintln!("AL_LOCAL_SHARE_DIRS is not set");
        return;
    };
    for project in dirs.split(';').filter(|entry| !entry.trim().is_empty()) {
        let folders: Vec<&str> = project.split('+').map(str::trim).collect();
        let (counts, reasons, routed_reasons) = measure(&folders).await;
        println!(
            "project {}: tests {}, routed {}, kept local {}, verdicts {} (pass {}, fail {}), not run {}",
            folders[0],
            counts.tests,
            counts.routed,
            counts.local,
            counts.passed + counts.failed,
            counts.passed,
            counts.failed,
            counts.not_run
        );
        print_grouped("not run", reasons);
        print_grouped("routed", routed_reasons);
    }
}

fn print_grouped(label: &str, reasons: Vec<String>) {
    let mut grouped: std::collections::BTreeMap<String, usize> = Default::default();
    for reason in reasons {
        let key: String = reason.chars().take(110).collect();
        *grouped.entry(key).or_default() += 1;
    }
    let mut grouped: Vec<_> = grouped.into_iter().collect();
    grouped.sort_by_key(|group| std::cmp::Reverse(group.1));
    for (reason, count) in grouped.iter().take(8) {
        println!("    {label} {count}: {reason}");
    }
}
