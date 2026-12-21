//! Pick a workspace overload only when the argument count identifies it.

use al_syntax::binding::{ancestors, outermost_name};
use std::ops::RangeInclusive;
use tree_sitter::Node;

/// The arguments of this name's call. Nested calls have their own expression
/// lists. A comment can come before the list or between the name and `(`.
pub(crate) fn argument_count(node: Node<'_>) -> Option<usize> {
    let name = outermost_name(node);
    let parent = name.parent()?;
    let call = match parent.kind() {
        "member_call_suffix" | "scope_call_suffix"
            if parent.child_by_field_name("member") == Some(name) =>
        {
            parent
        }
        "primary_expression" => match next_sibling(parent) {
            Some(suffix) if suffix.kind() == "call_suffix" => suffix,
            None => return implicit_call(parent),
            _ => return None,
        },
        "member_suffix" | "scope_suffix" => return implicit_call(parent),
        _ => return None,
    };
    let arguments = call.child_by_field_name("call")?;
    if arguments.has_error() {
        return None;
    }
    let mut cursor = arguments.walk();
    let list = arguments
        .named_children(&mut cursor)
        .find(|child| child.kind() == "expression_list");
    Some(list.map_or(0, |list| {
        list.children_by_field_name("argument", &mut list.walk())
            .count()
    }))
}

fn next_sibling(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.next_sibling(), |n| n.next_sibling()).find(|n| n.kind() != "comment")
}

/// With no closing parenthesis or semicolon, recovery can put the opening
/// parenthesis directly under ERROR and lose the receiver's scope entirely.
/// A name-only workspace search would then pick the first matching procedure.
pub(crate) fn is_recovered_call(node: Node<'_>) -> bool {
    let name = outermost_name(node);
    let callee = name
        .parent()
        .filter(|n| n.kind() == "primary_expression")
        .unwrap_or(name);
    callee.parent().is_some_and(|parent| parent.is_error())
        && next_sibling(callee).is_some_and(|next| next.kind() == "(")
}

/// AL allows `Post;`, `P.Post;` and values such as `P.Amount + 1`. Require
/// an expression boundary. Recovery can leave the opening parenthesis of
/// `P.Post(;` in an adjacent error node.
fn implicit_call(callee: Node<'_>) -> Option<usize> {
    let postfix = callee.parent()?;
    if postfix.kind() != "postfix_expression" || postfix.end_byte() != callee.end_byte() {
        return None;
    }
    let next = ancestors(callee)
        .take_while(|parent| parent.end_byte() == callee.end_byte())
        .find_map(next_sibling)?;
    matches!(
        next.kind(),
        "semicolon"
            | "kw_end"
            | "kw_then"
            | "kw_else"
            | "kw_do"
            | "kw_until"
            | "kw_to"
            | "kw_downto"
            | "kw_of"
            | "binary_operator"
            | "comma"
            | ")"
    )
    .then_some(0)
}

/// A same-name group exists, but choosing a declaration would require
/// guessing argument types or completing a broken call. Stop name-only
/// fallbacks from reporting an unrelated declaration.
#[derive(Debug)]
pub(crate) struct Ambiguous;

/// Rename's collision check asks whether a name exists, even when several
/// overloads share it. A navigation query needs a unique declaration.
#[derive(Clone, Copy)]
pub(crate) enum ProcedureLookup {
    ByName,
    Call(Option<usize>),
}

/// Only trailing parameters with defaults can be omitted. Keep the same
/// arities for navigation, rename safety and reference lenses.
pub(crate) fn parameter_counts(declaration: Node<'_>) -> Option<RangeInclusive<usize>> {
    let list = declaration.child_by_field_name("parameters")?;
    if list.has_error() {
        return None;
    }
    let (mut required, mut total) = (0, 0);
    for parameter in list
        .named_children(&mut list.walk())
        .filter(|n| n.kind() == "parameter")
    {
        total += 1;
        if parameter.child_by_field_name("default").is_none() {
            required = total;
        }
    }
    Some(required..=total)
}

/// A `local` procedure can only be called from its own object.
pub(crate) fn is_local(declaration: Node<'_>) -> bool {
    declaration
        .named_children(&mut declaration.walk())
        .filter(|child| child.kind() == "member_modifier")
        .any(|modifier| {
            modifier
                .named_child(0)
                .is_some_and(|kw| kw.kind() == "kw_local")
        })
}

/// Keep the common single-declaration lookup independent of the parse of
/// the call. Only overloads need a second look at their parameter lists.
/// A call from another object cannot reach a `local` overload, so when the
/// argument count fits several, only the visible ones stay in the choice.
pub(crate) fn select_overload<'tree, T>(
    mut candidates: impl Iterator<Item = T>,
    lookup: ProcedureLookup,
    from_another_object: bool,
    declaration: impl Fn(&T) -> Option<Node<'tree>>,
) -> Result<Option<T>, Ambiguous> {
    let Some(first) = candidates.next() else {
        return Ok(None);
    };
    let ProcedureLookup::Call(arguments) = lookup else {
        return Ok(Some(first));
    };
    let Some(second) = candidates.next() else {
        return Ok(Some(first));
    };
    let count = arguments.ok_or(Ambiguous)?;
    let mut fitting = Vec::new();
    for candidate in [first, second].into_iter().chain(candidates) {
        let node = declaration(&candidate).ok_or(Ambiguous)?;
        let arities = parameter_counts(node).ok_or(Ambiguous)?;
        if arities.contains(&count) {
            fitting.push((candidate, is_local(node)));
        }
    }
    if fitting.len() > 1 && from_another_object {
        fitting.retain(|(_, local)| !local);
    }
    match fitting.len() {
        1 => Ok(fitting.pop().map(|(candidate, _)| candidate)),
        _ => Err(Ambiguous),
    }
}
