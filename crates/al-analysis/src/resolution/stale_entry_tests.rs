//! Member completion and hover after an edit, when the symbol index still
//! holds the workspace entries of the last call graph build.

use al_workspace::Workspace;
use url::Url;

use super::test_support::{completion_items_for_receiver, resolve_member};
use super::ResolvedType;

fn open_and_index(ws: &Workspace, uri: &Url, text: &str) {
    ws.documents
        .replace_or_open(uri.clone(), text.to_string())
        .unwrap();
    al_workspace::on_document_change(ws, uri, text);
}

fn labels(ws: &Workspace, type_name: &str, subtype: &str) -> Vec<String> {
    let receiver = ResolvedType {
        type_name: type_name.to_string(),
        type_subtype: Some(subtype.to_string()),
    };
    completion_items_for_receiver(ws, &receiver)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

const IMPL: &str = "codeunit 50100 Impl\n{\n    procedure Keep()\n    begin\n    end;\n\n    procedure Gone()\n    begin\n    end;\n}\n";

/// A procedure removed after a graph build is neither offered nor resolved
/// for hover, and the one that stays is.
#[test]
fn a_removed_procedure_is_not_offered_or_resolved_after_an_edit() {
    let ws = Workspace::new();
    let uri = Url::parse("file:///proj/Impl.al").unwrap();
    open_and_index(&ws, &uri, IMPL);
    drop(ws.get_or_build_call_graph().unwrap());
    open_and_index(
        &ws,
        &uri,
        &IMPL.replace("\n    procedure Gone()\n    begin\n    end;\n", ""),
    );
    let offered = labels(&ws, "Codeunit", "Impl");
    assert!(offered.iter().any(|label| label == "Keep"), "{offered:?}");
    assert!(!offered.iter().any(|label| label == "Gone"), "{offered:?}");
    let receiver = ResolvedType {
        type_name: "Codeunit".to_string(),
        type_subtype: Some("Impl".to_string()),
    };
    assert!(resolve_member(&ws, &uri, &receiver, "Gone").is_none());
}

const EXTENSION: &str = "tableextension 50101 CustExt extends Customer\n{\n    fields\n    {\n        field(50100; \"Ext Field\"; Integer) { }\n    }\n\n    procedure ExtProc()\n    begin\n    end;\n}\n";

/// A field renamed in a workspace extension of a package table is offered
/// under its new name only, and the extension's procedure is offered.
#[test]
fn a_workspace_extension_of_a_package_table_is_read_from_source() {
    let ws = Workspace::new();
    ws.symbols.add_entries(&[al_symbols::SymbolEntry {
        kind: al_symbols::ObjectKind::Table,
        id: 18,
        name: "Customer".to_string(),
        package: "Base Application".to_string(),
        fields: vec![super::test_support::field(1, "No.", "Code[20]")],
        ..Default::default()
    }]);
    let uri = Url::parse("file:///proj/CustExt.al").unwrap();
    open_and_index(&ws, &uri, EXTENSION);
    drop(ws.get_or_build_call_graph().unwrap());
    open_and_index(&ws, &uri, &EXTENSION.replace("Ext Field", "New Field"));
    let offered = labels(&ws, "Record", "Customer");
    for label in ["No.", "New Field", "ExtProc"] {
        assert!(
            offered.iter().any(|item| item == label),
            "{label}: {offered:?}"
        );
    }
    assert!(
        !offered.iter().any(|item| item == "Ext Field"),
        "{offered:?}"
    );
}
