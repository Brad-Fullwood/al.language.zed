//! Timing of the single file diagnostics pass after an edit, with a package
//! set of Base Application size. Run by hand:
//! `cargo test -p al-analysis --test binding_pass_timing -- --ignored --nocapture`
//!
//! The repository has no package of that size, so the packages are synthetic:
//! 2,000 tables with 50 fields and 20 methods each and 500 table extensions
//! with 10 fields each. The workspace files are the AL project in
//! `crates/al-test-harness/data/test_al_project`.

use al_symbols::model::{FieldSymbol, MethodSymbol, ObjectKind, SymbolEntry};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn field(id: i32, name: String) -> FieldSymbol {
    FieldSymbol {
        id,
        name,
        type_name: "Code[20]".to_string(),
        properties: Vec::new(),
    }
}

fn method(name: String) -> MethodSymbol {
    MethodSymbol {
        name,
        parameters: Vec::new(),
        return_type: None,
        attributes: Vec::new(),
        is_local: false,
        is_internal: false,
        is_protected: false,
    }
}

fn package_entries() -> Vec<SymbolEntry> {
    let mut entries = Vec::new();
    for table in 0..2_000 {
        entries.push(SymbolEntry {
            kind: ObjectKind::Table,
            id: 1_000 + table,
            name: format!("Package Table {table}"),
            package: "Base Application".to_string(),
            fields: (0..50)
                .map(|f| field(f + 1, format!("Package Field {f}")))
                .collect(),
            methods: (0..20)
                .map(|m| method(format!("PackageMethod{m}")))
                .collect(),
            ..Default::default()
        });
    }
    for extension in 0..500 {
        entries.push(SymbolEntry {
            kind: ObjectKind::TableExtension,
            id: 10_000 + extension,
            name: format!("Package Extension {extension}"),
            package: "Base Application".to_string(),
            extends: Some(format!("Package Table {extension}")),
            fields: (0..10)
                .map(|f| field(50_000 + f, format!("Extension Field {extension} {f}")))
                .collect(),
            ..Default::default()
        });
    }
    entries
}

#[test]
#[ignore = "timing, run by hand"]
fn single_file_pass_after_an_edit() {
    let ws = al_workspace::Workspace::new();
    ws.symbols.add_entries_owned(package_entries());

    let before = LIVE.load(Ordering::Relaxed);
    let mut binding = al_emit::binding::BindingSymbols::new();
    for entry in ws.symbols.all_entries() {
        binding.add_entry(&entry);
    }
    let held = LIVE.load(Ordering::Relaxed) - before;
    drop(binding);
    println!("package binding table: {:.1} MB", held as f64 / 1_048_576.0);

    let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../al-test-harness/data/test_al_project/src")
        .canonicalize()
        .unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&project).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "al") {
            let text = std::fs::read_to_string(&path).unwrap();
            let uri = url::Url::from_file_path(&path).unwrap();
            ws.documents.open(uri.clone(), text.clone()).unwrap();
            al_workspace::on_document_change(&ws, &uri, &text);
            files.push((uri, text));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let config = al_project::config::AlConfig::default();
    let (uri, text) = &files[0];

    let mut times = Vec::new();
    for _ in 0..12 {
        al_workspace::on_document_change(&ws, uri, text);
        let start = std::time::Instant::now();
        al_analysis::queries::diagnostics::syntax_diagnostics_fast_at_root(&ws, uri, &config, None);
        times.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    let mut steady = times[2..].to_vec();
    steady.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "files {}, single file pass after an edit: median {:.1} ms, min {:.1} ms, max {:.1} ms",
        files.len(),
        steady[steady.len() / 2],
        steady[0],
        steady[steady.len() - 1]
    );
}
