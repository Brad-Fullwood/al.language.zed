//! Sorts and formats every AL file of a source checkout and parses the results.
//!
//! The check runs only when `AL_CORPUS_DIR` names a folder, so a plain
//! `cargo test` skips it:
//!
//! ```text
//! AL_CORPUS_DIR=<checkout> cargo test -p al-syntax --test corpus_transforms -- --ignored --nocapture
//! ```
//!
//! For each file that decodes as UTF-8 and parses without errors it checks that
//! sorting and formatting add no syntax error and that a second run of either
//! changes nothing. Each failure names the checkout revision, the path and the
//! first member that differs. `AL_CORPUS_THREADS` sets the thread count
//! (default 4) and `AL_CORPUS_REFUSED=1` also lists the files that sorting
//! refuses. A folder that holds several checkouts, such as the clones that
//! `tree-sitter-al/tests/run_repo_tests.sh` keeps, is checked one checkout at a
//! time.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use al_syntax::{format_al, sort_members, AlParser, FormatOptions};

#[derive(Default)]
struct Report {
    counts: BTreeMap<String, usize>,
    failures: Vec<String>,
    refused: Vec<String>,
}

impl Report {
    fn count(&mut self, name: &str) {
        *self.counts.entry(name.to_string()).or_default() += 1;
    }

    fn merge(&mut self, other: Report) {
        for (name, count) in other.counts {
            *self.counts.entry(name).or_default() += count;
        }
        self.failures.extend(other.failures);
        self.refused.extend(other.refused);
    }
}

fn collect_al_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("corpus folder must be readable") {
        let entry = entry.expect("corpus entry must be readable");
        let kind = entry.file_type().expect("corpus entry must have a type");
        let path = entry.path();
        if kind.is_dir() {
            if entry.file_name() != ".git" {
                collect_al_files(&path, files);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
        {
            files.push(path);
        }
    }
}

/// The first procedure or trigger of `before` whose text is not in `after`.
fn first_changed_member(before: &str, after: &str) -> String {
    let parsed = AlParser::parse_quick(before);
    let mut found = None;
    al_syntax::walk_tree_until(parsed.tree.root_node(), &mut |node| {
        if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            let text = &before[node.byte_range()];
            if !after.contains(text) {
                let name = node
                    .child_by_field_name("name")
                    .map_or("?", |name| &before[name.byte_range()]);
                found = Some(format!("{name} (line {})", node.start_position().row + 1));
                return false;
            }
        }
        true
    });
    found.unwrap_or_else(|| {
        before
            .lines()
            .zip(after.lines())
            .position(|(a, b)| a != b)
            .map_or_else(
                || "no member".to_string(),
                |row| format!("no member, first at line {}", row + 1),
            )
    })
}

fn parses(text: &str) -> bool {
    AlParser::parse_quick(text).errors.is_empty()
}

fn check_file(path: &Path, report: &mut Report) {
    report.count("files");
    let bytes = std::fs::read(path).expect("corpus file must be readable");
    let Ok(text) = String::from_utf8(bytes) else {
        report.count("not UTF-8");
        return;
    };
    if !parses(&text) {
        report.count("syntax errors in the source");
        return;
    }

    match sort_members::<&str>(&text, &[]) {
        Err(reason) => {
            report.count("sort refused");
            report.refused.push(format!("{}: {reason}", path.display()));
        }
        Ok(sorted) => {
            if sorted != text {
                report.count("sort changed");
                if !parses(&sorted) {
                    report.count("sort new errors");
                    report.failures.push(format!(
                        "sort adds a syntax error: {}: {}",
                        path.display(),
                        first_changed_member(&text, &sorted)
                    ));
                }
                if sort_members::<&str>(&sorted, &[]).as_ref() != Ok(&sorted) {
                    report.count("sort repeat");
                    report.failures.push(format!(
                        "a second sort differs: {}: {}",
                        path.display(),
                        first_changed_member(&text, &sorted)
                    ));
                }
            }
        }
    }

    let options = FormatOptions::default();
    let formatted = format_al(&text, &options);
    if formatted != text {
        report.count("format changed");
        if !parses(&formatted) {
            report.count("format new errors");
            report.failures.push(format!(
                "format adds a syntax error: {}: {}",
                path.display(),
                first_changed_member(&text, &formatted)
            ));
        }
    }
    let again = format_al(&formatted, &options);
    if again != formatted {
        report.count("format repeat");
        report.failures.push(format!(
            "a second format differs: {}: {}",
            path.display(),
            first_changed_member(&formatted, &again)
        ));
    }
}

/// `root` itself, or the checkouts directly under it.
fn checkouts(root: &Path) -> Vec<PathBuf> {
    if root.join(".git").exists() {
        return vec![root.to_path_buf()];
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("AL_CORPUS_DIR must be readable")
        .map(|entry| entry.expect("corpus entry must be readable").path())
        .filter(|path| path.join(".git").exists())
        .collect();
    found.sort();
    if found.is_empty() {
        found.push(root.to_path_buf());
    }
    found
}

fn revision_of(checkout: &Path) -> String {
    if !checkout.join(".git").exists() {
        return "unknown".to_string();
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git must run to read the corpus revision");
    assert!(
        output.status.success(),
        "git cannot read the revision of {}",
        checkout.display()
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn check_checkout(checkout: &Path, threads: usize) -> Report {
    let mut files = Vec::new();
    collect_al_files(checkout, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "no .al files under {}",
        checkout.display()
    );

    let next = AtomicUsize::new(0);
    let total = Mutex::new(Report::default());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut report = Report::default();
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    check_file(path, &mut report);
                }
                total.lock().unwrap().merge(report);
            });
        }
    });
    let mut report = total.into_inner().unwrap();
    report.failures.sort();
    report.refused.sort();
    report
}

#[test]
#[ignore = "needs AL_CORPUS_DIR, a folder of AL source"]
fn sorting_and_formatting_a_corpus_is_stable() {
    let root = PathBuf::from(
        std::env::var_os("AL_CORPUS_DIR").expect("AL_CORPUS_DIR must name a folder of AL source"),
    );
    let threads = std::env::var("AL_CORPUS_THREADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);
    let list_refused = std::env::var_os("AL_CORPUS_REFUSED").is_some();

    let mut failed = Vec::new();
    for checkout in checkouts(&root) {
        let revision = revision_of(&checkout);
        let report = check_checkout(&checkout, threads);
        println!("{} at revision {revision}", checkout.display());
        for (name, count) in &report.counts {
            println!("{name}: {count}");
        }
        if list_refused {
            for refused in &report.refused {
                println!("refused: {refused}");
            }
        }
        for failure in &report.failures {
            println!("{failure}");
        }
        if !report.failures.is_empty() {
            failed.push(format!(
                "{} failures in {} at revision {revision}",
                report.failures.len(),
                checkout.display()
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
