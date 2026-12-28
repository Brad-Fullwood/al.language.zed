//! Document symbol extraction from tree-sitter trees.

mod callable;
mod controls;
mod kinds;
mod labels;
mod object;
mod reuse;
mod section;
mod variables;

#[cfg(test)]
mod test_support;

/// How deep the outline nests sections, controls, data items and
/// executable scopes. A symbol at this depth is listed without its
/// children. Each level is a native call of about 5 KiB in a debug build,
/// so a generated or hostile file with thousands of nested `group` or
/// `begin` blocks would otherwise overflow the thread stack. 64 levels fit
/// in a 512 KiB stack. AL code written by hand stays far below it.
pub(crate) const MAX_SYMBOL_DEPTH: usize = 64;

use crate::types::SyntaxDocumentSymbol as DocumentSymbol;
use object::{extract_namespace_symbol, extract_object_symbol};
pub use reuse::extract_document_symbols_after_edit;
use reuse::PreviousCallables;
use tracing::debug;
use tree_sitter::{Node, Tree};

/// Extract document symbols for the outline view.
///
/// Produces a hierarchical symbol tree:
/// - Top-level object (table, page, codeunit, etc.)
///   - Procedures and triggers
///     - Local variables
///     - Executable scopes (`begin`, `if`, `case`, loops, and `with`)
///   - Fields (for tables)
///   - Controls and actions (for pages)
///   - Data items (for reports)
///   - Keys
///   - Enum values
pub fn extract_document_symbols(tree: &Tree, text: &str) -> Vec<DocumentSymbol> {
    extract_document_symbols_under(tree.root_node(), text)
}

/// [`extract_document_symbols`] under one node.
///
/// `root` may itself be an `object_declaration`, which is how a caller holding
/// one object of a multi-object file asks for that object's symbols alone.
pub fn extract_document_symbols_under(root: Node<'_>, text: &str) -> Vec<DocumentSymbol> {
    extract_symbols(root, text, &PreviousCallables::default())
}

fn extract_symbols(
    root: Node<'_>,
    text: &str,
    previous: &PreviousCallables<'_>,
) -> Vec<DocumentSymbol> {
    let source = text.as_bytes();
    let mut symbols = Vec::new();

    if root.kind() == "object_declaration" {
        return extract_object_symbol(root, source, previous)
            .into_iter()
            .collect();
    }

    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "object_declaration" => {
                if let Some(sym) = extract_object_symbol(child, source, previous) {
                    symbols.push(sym);
                }
            }
            "namespace_or_using_declaration" => {
                if let Some(sym) = extract_namespace_symbol(child, source) {
                    symbols.push(sym);
                }
            }
            _ => {}
        }
    }

    debug!(total = symbols.len(), "extract_document_symbols: complete");
    symbols
}
