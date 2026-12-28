//! Pick a workspace overload only when the argument count identifies it.

use al_syntax::binding::{ancestors, next_non_comment, outermost_name};
use std::ops::RangeInclusive;
use tree_sitter::Node;

/// A bare value and a call with empty parentheses can both take zero
/// arguments but resolve to different declarations. Preserve the syntax
/// even when the argument list is incomplete and the arity is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CallSyntax {
    Explicit(Option<usize>),
    Implicit,
    Other,
}

impl CallSyntax {
    pub(crate) fn at(node: Node<'_>) -> Self {
        let name = outermost_name(node);
        let Some(parent) = name.parent() else {
            return Self::Other;
        };
        let call = match parent.kind() {
            "member_call_suffix" | "scope_call_suffix"
                if parent.child_by_field_name("member") == Some(name) =>
            {
                parent
            }
            "primary_expression" => match next_non_comment(parent) {
                Some(suffix) if suffix.kind() == "call_suffix" => suffix,
                None => return implicit_call(parent),
                _ => return Self::Other,
            },
            "member_suffix" | "scope_suffix" => return implicit_call(parent),
            "parenthesized_block" | "bracketed_block" if al_syntax::binding::is_call(name) => {
                return Self::Explicit(None)
            }
            _ => return Self::Other,
        };
        Self::Explicit(count_arguments(call))
    }

    pub(crate) fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit(_))
    }

    pub(crate) fn argument_count(self) -> Option<usize> {
        match self {
            Self::Explicit(count) => count,
            Self::Implicit => Some(0),
            Self::Other => None,
        }
    }
}

pub(crate) fn argument_count(node: Node<'_>) -> Option<usize> {
    CallSyntax::at(node).argument_count()
}

fn count_arguments(call: Node<'_>) -> Option<usize> {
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
        && next_non_comment(callee).is_some_and(|next| next.kind() == "(")
}

/// AL allows `Post;`, `P.Post;` and values such as `P.Amount + 1`. Require
/// an expression boundary. Recovery can leave the opening parenthesis of
/// `P.Post(;` in an adjacent error node.
fn implicit_call(callee: Node<'_>) -> CallSyntax {
    let Some(postfix) = callee.parent() else {
        return CallSyntax::Other;
    };
    if postfix.kind() != "postfix_expression" || postfix.end_byte() != callee.end_byte() {
        return CallSyntax::Other;
    }
    let next = ancestors(callee)
        .take_while(|parent| parent.end_byte() == callee.end_byte())
        .find_map(next_non_comment);
    if next.is_some_and(|next| {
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
    }) {
        CallSyntax::Implicit
    } else {
        CallSyntax::Other
    }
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
