//! The extension check (AL-NC005) with and without a loaded package.

use al_project::config::AlConfig;
use al_workspace::Workspace;
use url::Url;

use super::diagnostics::{native_workspace_diagnostics_at_root, syntax_diagnostics_fast_at_root};

const MISSING_BASE: &str = "tableextension 50101 FooExt extends Custmer\n{\n}\n";

fn open_and_index(ws: &Workspace, uri: &Url, text: &str) {
    ws.documents
        .replace_or_open(uri.clone(), text.to_string())
        .unwrap();
    al_workspace::on_document_change(ws, uri, text);
}

/// Whether the fast pass or the workspace pass reports AL-NC005 on `uri`.
fn reports_dangling_extension(ws: &Workspace, uri: &Url) -> bool {
    let config = AlConfig::default();
    let path = uri.to_file_path().unwrap();
    let fast = syntax_diagnostics_fast_at_root(ws, uri, &config, None)
        .into_iter()
        .map(|diagnostic| diagnostic.code);
    let workspace = native_workspace_diagnostics_at_root(ws, &config, None)
        .into_iter()
        .filter(|(file, _)| *file == path)
        .map(|(_, diagnostic)| diagnostic.code);
    fast.chain(workspace).any(|code| code == "AL-NC005")
}

/// An extension of a table that is in neither the workspace nor a package,
/// opened in a workspace with no package loaded, and the result before and
/// after a call graph build.
fn reported_before_and_after_a_build(with_package: bool) -> (bool, bool) {
    let ws = Workspace::new();
    if with_package {
        ws.symbols.add_entries(&[al_symbols::model::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            ..Default::default()
        }]);
    }
    let ext = Url::parse("file:///proj/FooExt.al").unwrap();
    open_and_index(&ws, &ext, MISSING_BASE);
    let before = reports_dangling_extension(&ws, &ext);
    drop(ws.get_or_build_call_graph().unwrap());
    (before, reports_dangling_extension(&ws, &ext))
}

/// Without a package the base app is unknown, so no extension is reported,
/// before or after a call graph build.
#[test]
fn no_dangling_extension_is_reported_when_no_package_is_loaded() {
    assert_eq!(reported_before_and_after_a_build(false), (false, false));
}

/// The same extension is reported once a package is loaded, so the test
/// above checks the package condition and not a file the check skips.
#[test]
fn the_same_extension_is_reported_with_a_package_loaded() {
    assert_eq!(reported_before_and_after_a_build(true), (true, true));
}
