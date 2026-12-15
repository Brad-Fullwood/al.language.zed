//! Runs the native build's body checks over every app of a source corpus and
//! fails on each error that Microsoft's compiler does not give.
//!
//! The check runs only when `AL_CORPUS_DIR` names a folder, so a plain
//! `cargo test` skips it:
//!
//! ```text
//! AL_CORPUS_DIR=<folder> AL_CORPUS_PACKAGES=<folder of .app files> \
//!     cargo test -p al-emit --test corpus_native_checks -- --ignored --nocapture
//! ```
//!
//! Every folder with an `app.json` under `AL_CORPUS_DIR` is built as one
//! project, with the packages in `AL_CORPUS_PACKAGES` (none when unset). The
//! corpus is code that compiles with `alc`, so an error of a code in
//! [`CHECK_CODES`] in a file without syntax errors is a false error. The test
//! prints the counts per code and severity, and each false error.
//! `AL_CORPUS_THREADS` sets the thread count (default 4).
//!
//! An app under a folder named with a two letter country code, such as
//! `Apps/DK`, is left out unless `AL_CORPUS_COUNTRIES` is set. Such an app
//! builds on its country's Base Application, and the packages of a corpus are
//! usually the worldwide (W1) release, which lacks the country's objects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use al_emit::{build_verified_app_from_project_with_packages, VerificationSeverity};

/// The codes of the checks of procedure and trigger bodies.
const CHECK_CODES: &[&str] = &[
    "AL0118", "AL0121", "AL0122", "AL0123", "AL0126", "AL0130", "AL0132", "AL0133", "AL0134",
    "AL0135", "AL0137", "AL0139", "AL0155", "AL0173", "AL0185", "AL0873",
];

/// Codes of syntax errors. A file with one is not checked further.
const SYNTAX_CODES: &[&str] = &["ALN0001", "ALN0002", "ALN0003"];

#[derive(Default)]
struct Report {
    apps: usize,
    files: usize,
    counts: BTreeMap<String, usize>,
    false_errors: Vec<String>,
}

fn is_country_folder(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.len() == 2 && name.iter().all(u8::is_ascii_uppercase)
}

fn app_folders(dir: &Path, countries: bool, found: &mut Vec<PathBuf>) {
    if dir.join("app.json").is_file() {
        found.push(dir.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && name != ".git"
            && (countries || !is_country_folder(&name))
        {
            app_folders(&entry.path(), countries, found);
        }
    }
}

fn count_al_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                count_al_files(&path)
            } else {
                usize::from(path.extension().is_some_and(|ext| ext == "al"))
            }
        })
        .sum()
}

fn check_app(app: &Path, packages: &[PathBuf], report: &mut Report) {
    let built = match build_verified_app_from_project_with_packages(
        app,
        "13.0.0.0",
        "2026-01-01T00:00:00Z",
        Some(packages),
    ) {
        Ok(built) => built,
        Err(error) => {
            *report
                .counts
                .entry("app not built".to_string())
                .or_default() += 1;
            println!("{}: {error}", app.display());
            return;
        }
    };
    report.apps += 1;
    report.files += count_al_files(app);
    let unparsed: std::collections::HashSet<&str> = built
        .diagnostics
        .iter()
        .filter(|d| SYNTAX_CODES.contains(&d.code))
        .map(|d| d.file.as_str())
        .collect();
    *report
        .counts
        .entry("files with syntax errors".to_string())
        .or_default() += unparsed.len();
    let mut wrong_files = std::collections::HashSet::new();
    for diagnostic in &built.diagnostics {
        let severity = match diagnostic.severity {
            VerificationSeverity::Error => "error",
            VerificationSeverity::Warning => "warning",
            VerificationSeverity::Info => "info",
        };
        *report
            .counts
            .entry(format!("{} {severity}", diagnostic.code))
            .or_default() += 1;
        if diagnostic.severity == VerificationSeverity::Error
            && CHECK_CODES.contains(&diagnostic.code)
            && !unparsed.contains(diagnostic.file.as_str())
        {
            wrong_files.insert(diagnostic.file.clone());
            report.false_errors.push(format!(
                "{}/{}:{}:{}: {} {}",
                app.display(),
                diagnostic.file,
                diagnostic.line,
                diagnostic.column,
                diagnostic.code,
                diagnostic.message
            ));
        }
    }
    *report
        .counts
        .entry("files with a false error".to_string())
        .or_default() += wrong_files.len();
}

#[test]
#[ignore = "needs AL_CORPUS_DIR, a folder of AL apps"]
fn the_body_checks_give_no_error_on_a_corpus_that_compiles() {
    let root = PathBuf::from(
        std::env::var_os("AL_CORPUS_DIR").expect("AL_CORPUS_DIR must name a folder of AL apps"),
    );
    let packages: Vec<PathBuf> = std::env::var_os("AL_CORPUS_PACKAGES")
        .map(|dir| {
            std::fs::read_dir(dir)
                .expect("AL_CORPUS_PACKAGES must be readable")
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
                .collect()
        })
        .unwrap_or_default();
    let threads = std::env::var("AL_CORPUS_THREADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);

    let mut apps = Vec::new();
    let countries = std::env::var_os("AL_CORPUS_COUNTRIES").is_some();
    app_folders(&root, countries, &mut apps);
    apps.sort();
    assert!(!apps.is_empty(), "no app.json under {}", root.display());

    let next = AtomicUsize::new(0);
    let total = Mutex::new(Report::default());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut report = Report::default();
                while let Some(app) = apps.get(next.fetch_add(1, Ordering::Relaxed)) {
                    check_app(app, &packages, &mut report);
                }
                let mut total = total.lock().unwrap();
                total.apps += report.apps;
                total.files += report.files;
                for (name, count) in report.counts {
                    *total.counts.entry(name).or_default() += count;
                }
                total.false_errors.extend(report.false_errors);
            });
        }
    });
    let mut report = total.into_inner().unwrap();
    report.false_errors.sort();
    println!(
        "{}: {} apps, {} files, {} packages",
        root.display(),
        report.apps,
        report.files,
        packages.len()
    );
    for (name, count) in &report.counts {
        println!("{name}: {count}");
    }
    for error in &report.false_errors {
        println!("{error}");
    }
    assert!(report.apps > 0 && report.files > 0);
    assert!(
        report.false_errors.is_empty(),
        "{} false errors",
        report.false_errors.len()
    );
}
