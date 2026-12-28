//! The uses of a procedure in the `[HandlerFunctions('A,B')]` lists of its
//! codeunit. `references` and `rename` read them here.

use al_syntax::IdentifierText;
use tree_sitter::{Node, Tree};
use url::Url;

use super::BindKey;
use crate::queries::tests::{is_framework_invoked_attribute, procedure_attributes};
use crate::queries::{Position, Range};

/// Bind a list entry as if the cursor were on its declaration. Only
/// prepareRename needs the original spelling range inside the literal.
pub(crate) struct Cursor<'a> {
    pub node: Node<'a>,
    pub position: Position,
    pub entry: Option<Range>,
}

pub(crate) fn handler_cursor<'a>(
    node: Node<'a>,
    text: &str,
    position: Position,
) -> Option<Cursor<'a>> {
    let original = Cursor {
        node,
        position,
        entry: None,
    };
    if node.kind() != "string" {
        return Some(original);
    }
    let Some(attribute) = al_syntax::find_ancestor(node, |n| n.kind() == "attribute") else {
        return Some(original);
    };
    let source = text.as_bytes();
    let entries = al_syntax::handler_list_entries(attribute, source);
    if entries.is_empty() {
        return Some(original);
    }
    for entry in entries {
        let range: Range = al_syntax::ts_range_to_syntax(&entry.range, source).into();
        if range.start.line == position.line
            && (range.start.character..range.end.character).contains(&position.character)
        {
            let object = enclosing_object_node(attribute)?;
            let named = handlers_named(object, source, &entry.name);
            let [handler] = named.as_slice() else {
                return None;
            };
            let declaration: Range = al_syntax::ts_range_to_syntax(&handler.range(), source).into();
            return Some(Cursor {
                node: *handler,
                position: declaration.start,
                entry: Some(range),
            });
        }
    }
    None
}

#[derive(Default)]
pub(crate) struct HandlerUses {
    pub ranges: Vec<tree_sitter::Range>,
    pub ambiguous_line: Option<u32>,
    pub collision_scope: Option<String>,
}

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
    destination: Option<&str>,
) -> HandlerUses {
    let uri = uri.as_str();
    let mut uses = HandlerUses::default();
    let destination = destination.filter(|new| !new.is_identifier(name));
    if !declarations.iter().any(|declaration| declaration.0 == uri) {
        return uses;
    }
    let source = text.as_bytes();
    al_syntax::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "attribute" {
            return;
        }
        let entries = al_syntax::handler_list_entries(node, source);
        if entries.is_empty() {
            return;
        }
        let lists_destination = destination
            .is_some_and(|new| entries.iter().any(|entry| entry.name.is_identifier(new)));
        let entries = entries
            .into_iter()
            .filter(|entry| entry.name.is_identifier(name))
            .collect::<Vec<_>>();
        if entries.is_empty() && !lists_destination {
            return;
        }
        let Some(object) = enclosing_object_node(node) else {
            return;
        };
        let named = handlers_named(object, source, name);
        let is_target = named.iter().any(|name_node| {
            let range: Range = al_syntax::ts_range_to_syntax(&name_node.range(), source).into();
            declarations.iter().any(|(file, line, character)| {
                file == uri && (*line, *character) == (range.start.line, range.start.character)
            })
        });
        if is_target && named.len() > 1 && !entries.is_empty() {
            // A list carries no arguments to select between overloads.
            uses.ambiguous_line
                .get_or_insert(node.start_position().row as u32 + 1);
        } else if is_target {
            // A procedure overload can have different parameters, but a list
            // cannot distinguish it from another handler of the same name.
            if lists_destination
                || destination.is_some_and(|new| !handlers_named(object, source, new).is_empty())
            {
                uses.collision_scope = Some(
                    object
                        .child_by_field_name("name")
                        .and_then(|node| al_syntax::node_text_clean(node, source))
                        .unwrap_or_else(|| uri.to_string()),
                );
            }
            uses.ranges
                .extend(entries.into_iter().map(|entry| entry.range));
        }
    });
    uses
}

fn enclosing_object_node(node: Node<'_>) -> Option<Node<'_>> {
    al_syntax::find_ancestor(node, |n| n.kind() == "object_declaration")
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
                    // The framework also invokes tests and lifecycle methods.
                    attribute
                        .child_by_field_name("name")
                        .and_then(|name| name.utf8_text(source).ok())
                        .is_some_and(|name| {
                            is_framework_invoked_attribute(name)
                                && name.to_ascii_lowercase().ends_with("handler")
                        })
                });
                if is_handler {
                    named.push(name_node);
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    named
}

#[cfg(test)]
mod tests;
