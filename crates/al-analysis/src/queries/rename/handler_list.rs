//! The uses of a procedure in the `[HandlerFunctions('A,B')]` lists of its
//! codeunit. `references` and `rename` read them here.

use al_syntax::IdentifierText;
use tree_sitter::{Node, Tree};
use url::Url;

use super::BindKey;
use crate::queries::tests::{is_framework_invoked_attribute, procedure_attributes};
use crate::queries::Range;

/// The places in the handler lists of one file that name one of the procedures
/// declared at `declarations`.
///
/// A list names procedures of the codeunit that holds the test. When that
/// codeunit has overloads of the name, the list means the one with a handler
/// attribute.
pub(crate) fn handler_list_uses(
    uri: &Url,
    text: &str,
    tree: &Tree,
    declarations: &[BindKey],
    name: &str,
) -> Vec<tree_sitter::Range> {
    let uri = uri.as_str();
    let mut uses = Vec::new();
    if !declarations.iter().any(|declaration| declaration.0 == uri) {
        return uses;
    }
    let source = text.as_bytes();
    al_syntax::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "attribute" {
            return;
        }
        let entries = al_syntax::handler_list_entries(node, source)
            .into_iter()
            .filter(|entry| entry.name.is_identifier(name))
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return;
        }
        let named = enclosing_object_node(node)
            .map(|object| handlers_named(object, source, name))
            .unwrap_or_default();
        let is_target = named.iter().any(|name_node| {
            let range: Range = al_syntax::ts_range_to_syntax(&name_node.range(), source).into();
            declarations.iter().any(|(file, line, character)| {
                file == uri && (*line, *character) == (range.start.line, range.start.character)
            })
        });
        if is_target {
            uses.extend(entries.into_iter().map(|entry| entry.range));
        }
    });
    uses
}

fn enclosing_object_node(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), |ancestor| ancestor.parent())
        .find(|ancestor| ancestor.kind() == "object_declaration")
}

/// The name nodes of the procedures of `object` that a handler list can mean
/// by `name`.
fn handlers_named<'a>(object: Node<'a>, source: &[u8], name: &str) -> Vec<Node<'a>> {
    let mut named = Vec::new();
    let mut pending = vec![object];
    while let Some(node) = pending.pop() {
        if node.kind() == "procedure_declaration" {
            let Some(name_node) = node.child_by_field_name("name") else {
                continue;
            };
            if al_syntax::node_text_clean(name_node, source)
                .is_some_and(|text| text.is_identifier(name))
            {
                let is_handler = procedure_attributes(node).iter().any(|attribute| {
                    attribute
                        .utf8_text(source)
                        .is_ok_and(is_framework_invoked_attribute)
                });
                named.push((name_node, is_handler));
            }
            continue;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    let any_handler = named.iter().any(|(_, is_handler)| *is_handler);
    named
        .into_iter()
        .filter(|(_, is_handler)| *is_handler || !any_handler)
        .map(|(node, _)| node)
        .collect()
}

#[cfg(test)]
mod tests;
