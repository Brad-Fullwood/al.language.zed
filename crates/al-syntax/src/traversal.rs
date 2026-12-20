//! Shared tree-sitter traversal helpers.
//!
//! Centralises the manual `did_visit` cursor loop that would otherwise appear
//! verbatim in every module that needs to walk a tree.

use tree_sitter::Node;

/// Walk every node in the subtree rooted at `root`, calling `visitor` on each
/// node in pre-order (parent before children).
///
/// The visitor receives each node exactly once.  The traversal uses an
/// iterative cursor loop to avoid stack overflows on deeply-nested trees.
pub fn walk_tree(root: Node, visitor: &mut impl FnMut(Node)) {
    walk_tree_until(root, &mut |node| {
        visitor(node);
        true
    });
}

/// Walk the subtree rooted at `root`, calling `visitor` on each node in
/// pre-order.  If `visitor` returns `false` the traversal stops immediately.
///
/// Returns `true` if the entire subtree was visited, `false` if the visitor
/// requested early termination.
pub fn walk_tree_until(root: Node, visitor: &mut impl FnMut(Node) -> bool) -> bool {
    let mut cursor = root.walk();
    let mut did_visit = false;
    loop {
        if !did_visit && !visitor(cursor.node()) {
            return false;
        }
        if !did_visit && cursor.goto_first_child() {
            did_visit = false;
            continue;
        }
        if cursor.goto_next_sibling() {
            did_visit = false;
            continue;
        }
        if cursor.goto_parent() {
            did_visit = true;
            continue;
        }
        break;
    }
    true
}

/// Visit the tree in pre-order, exposing the path from `root` to each
/// node's parent. Return false to skip that node's children, for example
/// when a single semantic token covers the entire subtree.
///
/// Tree-sitter's `Node::parent` searches down from the root. A cursor and
/// one stack let bulk operations reuse the path they have already walked.
pub fn walk_with_ancestors<'tree>(
    root: Node<'tree>,
    mut visit: impl FnMut(Node<'tree>, &[Node<'tree>]) -> bool,
) {
    let mut cursor = root.walk();
    let mut ancestors = Vec::new();
    loop {
        let node = cursor.node();
        if visit(node, &ancestors) && cursor.goto_first_child() {
            ancestors.push(node);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
            ancestors.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_a_procedure_keeps_the_path_to_its_next_sibling() {
        let text = "codeunit 50100 Posting { procedure First() begin CallOne(); end; procedure Second() begin CallTwo(); end; }";
        let parsed = crate::AlParser::parse_quick(text);
        let mut procedures = 0;
        let mut calls = Vec::new();
        walk_with_ancestors(parsed.tree.root_node(), |node, ancestors| {
            let mut parent = node.parent();
            for ancestor in ancestors.iter().rev() {
                assert_eq!(parent, Some(*ancestor));
                parent = ancestor.parent();
            }
            assert!(parent.is_none());
            if node.kind() == "procedure_declaration" {
                procedures += 1;
                return procedures != 1;
            }
            if crate::is_call_reference(node) {
                calls.push(node.utf8_text(text.as_bytes()).unwrap());
            }
            true
        });
        assert_eq!(procedures, 2);
        assert_eq!(calls, ["CallTwo"]);
    }
}
