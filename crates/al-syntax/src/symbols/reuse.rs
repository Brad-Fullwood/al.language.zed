//! Reuse outlines for procedures and triggers shared by two versions of a tree.

use super::DocumentSymbol;
use crate::{ts_range_to_syntax, SyntaxSymbolKind};
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

/// Extract the new outline using an earlier tree, its exact source and the
/// symbols extracted from that pair. Both trees stay alive during the lookup.
/// Tree-sitter node IDs are only meaningful while their trees are live.
pub fn extract_document_symbols_after_edit(
    tree: &Tree,
    text: &str,
    old_tree: &Tree,
    old_text: &str,
    old_symbols: &[DocumentSymbol],
) -> Vec<DocumentSymbol> {
    let old = PreviousCallables::collect(old_tree, old_text.as_bytes(), old_symbols);
    super::extract_symbols(tree.root_node(), text, &old)
}

struct Callable<'a> {
    kind: &'static str,
    text: &'a [u8],
    symbol: &'a DocumentSymbol,
}

#[derive(Default)]
pub(super) struct PreviousCallables<'a>(HashMap<usize, Callable<'a>>);

impl<'a> PreviousCallables<'a> {
    fn collect(tree: &'a Tree, source: &'a [u8], symbols: &'a [DocumentSymbol]) -> Self {
        let mut previous = Self::default();
        let root = tree.root_node();
        let mut cursor = root.walk();
        // The outline and the direct members are both in source order.
        // If error recovery changed the pairing, skip unmatched ranges.
        let mut callables = symbols
            .iter()
            .flat_map(|object| object.children.iter().flatten())
            .filter(|s| matches!(s.kind, SyntaxSymbolKind::Function | SyntaxSymbolKind::Event));
        for object in root.named_children(&mut cursor) {
            if object.kind() != "object_declaration" {
                continue;
            }
            let Some(body) = object.child_by_field_name("body") else {
                continue;
            };
            let mut inner = body.walk();
            for node in body.named_children(&mut inner) {
                if !matches!(
                    node.kind(),
                    "procedure_declaration"
                        | "event_procedure_declaration"
                        | "trigger_declaration"
                        | "event_declaration"
                ) {
                    continue;
                }
                let Some(symbol) = callables.next() else {
                    return previous;
                };
                if !node.has_error() && symbol.range == ts_range_to_syntax(&node.range(), source) {
                    previous.0.insert(
                        node.id(),
                        Callable {
                            kind: node.kind(),
                            text: &source[node.byte_range()],
                            symbol,
                        },
                    );
                }
            }
        }
        previous
    }

    pub(super) fn get(&self, node: Node, source: &[u8]) -> Option<DocumentSymbol> {
        let old = self.0.get(&node.id())?;
        // Node IDs survive insertions before the node. Even an equal byte
        // column may be a different UTF-16 column after a non-ASCII edit.
        (old.kind == node.kind()
            && old.symbol.range == ts_range_to_syntax(&node.range(), source)
            && old.text == &source[node.byte_range()])
            .then(|| old.symbol.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{extract_document_symbols, AlParser};

    #[test]
    fn only_shared_callables_at_the_same_utf16_position_can_reuse_their_children() {
        let source = "codeunit 50000 Example {\r\n\
            procedure Edit() begin Message('abcd'); end; procedure Inline() begin end;\r\n\
            procedure Other() begin if Ready then exit; end;\r\n\
            }";
        let next = source.replace("abcd", "🎯");
        let symbols: &[String] = &[];
        let old = AlParser::parse_editor_tree(source, symbols, None);
        let outline = extract_document_symbols(&old, source);
        let previous = PreviousCallables::collect(&old, source.as_bytes(), &outline);
        let edited = AlParser::parse_editor_tree(&next, symbols, Some((source, old.clone())));
        assert!(edited.root_node().has_changes());
        let mut reused = Vec::new();
        crate::walk_tree(edited.root_node(), &mut |node| {
            if node.kind() == "procedure_declaration" {
                reused.push(previous.get(node, next.as_bytes()).map(|s| s.name));
            }
        });
        assert_eq!(reused, [None, None, Some("Other".into())]);
        let actual = extract_document_symbols_after_edit(&edited, &next, &old, source, &outline);
        let expected = extract_document_symbols(&edited, &next);
        assert_eq!(actual, expected);
        let inline = |symbols: &[DocumentSymbol]| {
            symbols[0].children.as_ref().unwrap()[1]
                .selection_range
                .start
                .character
        };
        assert_eq!(inline(&actual) + 2, inline(&outline));
    }
}
