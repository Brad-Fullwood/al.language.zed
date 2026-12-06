//! Deeply nested files through every request an editor sends after a change
//! without a user action, on a thread with a small stack. A walk that
//! recurses once per nesting level overflows that stack and aborts the test
//! process.

use al_project::config::AlConfig;
use al_workspace::Workspace;
use url::Url;

use super::{AlDocumentSymbol, Position, Range};

const LEVELS: usize = 10_000;
const TOKEN_LEVELS: usize = 300;
const STACK: usize = 512 * 1024;

fn nested_page(levels: usize) -> String {
    let mut text =
        String::from("page 50100 Deep\n{\n    layout\n    {\n        area(Content)\n        {\n");
    for level in 0..levels {
        text.push_str(&format!("group(G{level})\n{{\n"));
    }
    text.push_str(&"}\n".repeat(levels));
    text.push_str("        }\n    }\n}\n");
    text
}

fn nested_report(levels: usize) -> String {
    let mut text = String::from("report 50100 Deep\n{\n    dataset\n    {\n");
    for level in 0..levels {
        text.push_str(&format!("dataitem(G{level}; Customer)\n{{\n"));
    }
    text.push_str(&"}\n".repeat(levels));
    text.push_str("    }\n}\n");
    text
}

fn nested_codeunit(levels: usize) -> String {
    let mut text = String::from("codeunit 50100 Deep\n{\n    procedure Run()\n    begin\n");
    text.push_str(&"begin\n".repeat(levels));
    text.push_str(&"end;\n".repeat(levels));
    text.push_str("    end;\n}\n");
    text
}

fn on_small_stack(run: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap();
}

/// A workspace with `text` open and indexed.
fn open(text: &str) -> (Workspace, Url) {
    let ws = Workspace::new();
    let uri = Url::parse("file:///proj/Deep.al").unwrap();
    ws.documents
        .replace_or_open(uri.clone(), text.to_string())
        .unwrap();
    al_workspace::on_document_change(&ws, &uri, text);
    (ws, uri)
}

/// Open and index `text`, then run document symbols, folding ranges,
/// semantic tokens (when `tokens`), both diagnostics passes, code lens,
/// inlay hints and the call graph build on a thread with a 512 KiB stack.
fn run_editor_requests(text: String, tokens: bool) {
    on_small_stack(move || {
        let (ws, uri) = open(&text);
        let symbols = super::symbols::document_symbols(&ws, &uri).unwrap();
        #[cfg(feature = "lsp")]
        drop(crate::lsp::flatten_document_symbols(symbols, &uri));
        #[cfg(not(feature = "lsp"))]
        drop(symbols);
        drop(super::folding::folding_ranges(&ws, &uri));
        if tokens {
            drop(super::semantic_tokens::semantic_tokens_full(&ws, &uri));
        }
        let config = AlConfig::default();
        drop(super::diagnostics::syntax_diagnostics_fast_at_root(
            &ws, &uri, &config, None,
        ));
        drop(super::diagnostics::native_workspace_diagnostics_at_root(
            &ws, &config, None,
        ));
        drop(super::code_lens::code_lens(&ws, &uri));
        let end = Position {
            line: text.lines().count() as u32,
            character: 0,
        };
        let range = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end,
        };
        drop(super::inlay_hints::inlay_hints(&ws, &uri, range));
        drop(ws.get_or_build_call_graph());
    });
}

#[test]
#[ignore = "needs the nesting cap in the al-emit symbol extraction"]
fn a_page_with_ten_thousand_nested_groups_is_served_on_a_small_stack() {
    run_editor_requests(nested_page(LEVELS), false);
}

#[test]
#[ignore = "needs the nesting cap in the al-emit symbol extraction"]
fn a_report_with_ten_thousand_nested_dataitems_is_served_on_a_small_stack() {
    run_editor_requests(nested_report(LEVELS), false);
}

#[test]
fn a_codeunit_with_ten_thousand_nested_blocks_is_served_on_a_small_stack() {
    run_editor_requests(nested_codeunit(LEVELS), true);
}

/// Semantic tokens look up the ancestors of each name, and each step up the
/// tree walks down from the root, so the time grows with the cube of the
/// depth. They run at 300 levels, which covers a walk per level on the
/// small stack, in seconds.
#[test]
fn semantic_tokens_of_a_deep_page_and_report_are_served_on_a_small_stack() {
    for text in [nested_page(TOKEN_LEVELS), nested_report(TOKEN_LEVELS)] {
        on_small_stack(move || {
            let (ws, uri) = open(&text);
            assert!(super::semantic_tokens::semantic_tokens_full(&ws, &uri).is_some());
        });
    }
}

/// The deepest chain of `symbols`, counting the `group` symbols.
fn nested_groups(symbols: &[AlDocumentSymbol]) -> usize {
    let mut deepest = 0;
    let mut stack: Vec<(&AlDocumentSymbol, usize)> = symbols.iter().map(|s| (s, 0)).collect();
    while let Some((symbol, depth)) = stack.pop() {
        let depth = depth + usize::from(symbol.name == "group");
        deepest = deepest.max(depth);
        for child in symbol.children.iter().flatten() {
            stack.push((child, depth));
        }
    }
    deepest
}

/// The outline stops at the depth cap and keeps the levels above it.
#[test]
fn the_outline_of_a_deep_page_stops_at_the_depth_cap() {
    let (ws, uri) = open(&nested_page(100));
    let symbols = super::symbols::document_symbols(&ws, &uri).unwrap();
    let groups = nested_groups(&symbols);
    assert!((58..=64).contains(&groups), "{groups} nested groups");
}
