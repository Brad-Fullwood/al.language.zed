//! `Name[index]` on an array variable or a Text/Code value: reading an
//! element and assigning one.
//!
//! The grammar keeps the text inside `[...]` as a run of tokens rather than an
//! expression node. A lone integer or variable is read directly; anything
//! else is parsed on its own as an expression and evaluated in the caller's
//! scope.

use al_syntax::IdentifierText;
use tree_sitter::Node;

use crate::interpreter::dispatch::DispatchCtx;
use crate::interpreter::eval_error;
use crate::interpreter::eval_expr::eval_expr;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::{owned_bytes, Value};

/// The variable name and `index_suffix` of `Name[index]`, looking through the
/// expression wrappers the grammar puts around it. `None` for anything else,
/// including `Rec.Field[1]` and `Name[1][2]`.
pub(crate) fn indexed_variable<'tree>(
    node: Node<'tree>,
    source: &[u8],
) -> Option<(String, Node<'tree>)> {
    let mut postfix = node;
    while matches!(postfix.kind(), "expression" | "unary_expression") {
        if postfix.named_child_count() != 1 {
            return None;
        }
        postfix = postfix.named_child(0)?;
    }
    if postfix.kind() != "postfix_expression" || postfix.named_child_count() != 2 {
        return None;
    }
    let primary = postfix.named_child(0)?;
    let suffix = postfix.named_child(1)?;
    if primary.kind() != "primary_expression" || suffix.kind() != "index_suffix" {
        return None;
    }
    // `Page[1]` or `Code[2]` on a variable named after a keyword parses the
    // name as a keyword node.
    let name = primary
        .named_child(0)
        .filter(|n| matches!(n.kind(), "name" | "object_keyword" | "type_keyword"))?;
    let text = name.utf8_text(source).ok()?;
    Some((text.unquote_identifier().to_ascii_lowercase(), suffix))
}

/// The 1-based position an `index_suffix` names.
pub(crate) fn eval_index(
    suffix: Node<'_>,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<i64, Eval> {
    let block = suffix.child_by_field_name("index").unwrap_or(suffix);
    let text = block
        .utf8_text(source)
        .unwrap_or_default()
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    if text.contains(',') {
        return Err(crate::interpreter::unsupported_error(format!(
            "indexing with several dimensions ([{text}])"
        )));
    }
    let value = if let Ok(literal) = text.parse::<i64>() {
        Value::Integer(literal)
    } else if let Some(value) = stack.lookup(&text.unquote_identifier().to_ascii_lowercase()) {
        value.clone()
    } else {
        eval_standalone_expression(text, stack, ctx)?
    };
    match value {
        Value::Integer(index) | Value::BigInteger(index) => Ok(index),
        other => Err(eval_error(format!(
            "an index must be an Integer, got {}",
            other.type_name()
        ))),
    }
}

/// Evaluate `text` as an AL expression in the caller's scope: an index, or
/// a case label with a leading minus. Coverage is paused so the throwaway
/// tree's positions are not recorded against the caller's file.
pub(crate) fn eval_standalone_expression(
    text: &str,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<Value, Eval> {
    let wrapper = format!("codeunit 1 Index {{ procedure Index() begin exit({text}); end; }}");
    let parsed = al_syntax::parser::AlParser::parse_quick(&wrapper);
    let root = parsed.tree.root_node();
    let expression = find_exit_expression(root)
        .filter(|_| !root.has_error())
        .ok_or_else(|| eval_error(format!("'{text}' is not an expression")))?;
    let coverage = ctx.coverage.take();
    let result = eval_expr(expression, wrapper.as_bytes(), stack, ctx);
    ctx.coverage = coverage;
    match result {
        Eval::Normal(value) => Ok(value),
        other => Err(other),
    }
}

fn find_exit_expression(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "expression" {
        return Some(node);
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
    children.into_iter().find_map(find_exit_expression)
}

/// Checked zero-based position of a 1-based `index` into `len` elements.
fn position(index: i64, len: usize, name: &str) -> Result<usize, Eval> {
    index
        .checked_sub(1)
        .and_then(|zero_based| usize::try_from(zero_based).ok())
        .filter(|zero_based| *zero_based < len)
        .ok_or_else(|| {
            eval_error(format!(
                "index {index} is outside the bounds of '{name}' (1..{len})"
            ))
        })
}

/// `Name[index]` as a value: the array element, or the character of a Text.
pub(crate) fn read_element(
    name: &str,
    suffix: Node<'_>,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    match eval_index(suffix, source, stack, ctx)
        .and_then(|index| read_element_at(name, index, stack))
    {
        Ok(value) => Eval::Normal(value),
        Err(error) => error,
    }
}

/// `Name[index] := value`. `combine` turns the element's current value and
/// `value` into the stored one (the base operator of `+=` and friends).
pub(crate) fn write_element(
    name: &str,
    suffix: Node<'_>,
    source: &[u8],
    value: Value,
    combine: &dyn Fn(Value, Value) -> Eval,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    match eval_index(suffix, source, stack, ctx) {
        Ok(index) => write_element_at(name, index, value, combine, stack),
        Err(error) => error,
    }
}

/// `Name[index] := value` for an `index` already evaluated: the element of
/// an array, or the character of a Text.
pub(crate) fn write_element_at(
    name: &str,
    index: i64,
    value: Value,
    combine: &dyn Fn(Value, Value) -> Eval,
    stack: &mut ScopeStack,
) -> Eval {
    let current = match read_element_at(name, index, stack) {
        Ok(current) => current,
        Err(error) => return error,
    };
    let value = match combine(current, value) {
        Eval::Normal(value) => value,
        other => return other,
    };
    let Some(mut slot) = stack.lookup_slot_mut(name) else {
        return crate::interpreter::unsupported_error(format!("unbound identifier: {name}"));
    };
    let is_code = matches!(slot.value(), Value::Code(_));
    match slot.value_mut() {
        Value::Array(items) => {
            let at = (index - 1) as usize;
            let value = match Value::coerce_into_slot(&items[at], value, None) {
                Ok(value) => value,
                Err(message) => return eval_error(message),
            };
            // The element's text counts toward the test's total in place of
            // the text it held, for as long as the array's frame lives.
            let old = owned_bytes(&items[at]);
            if let Err(message) = slot.recount("Array element assignment", old, owned_bytes(&value))
            {
                return eval_error(message);
            }
            if let Value::Array(items) = slot.value_mut() {
                items[at] = value;
            }
        }
        Value::Text(text) | Value::Code(text) => {
            let mut replacement = match value {
                Value::Char(c) => c,
                Value::Text(t) | Value::Code(t) if t.chars().count() == 1 => {
                    t.chars().next().unwrap_or(' ')
                }
                other => {
                    return eval_error(format!(
                        "a character of '{name}' takes a Char, got {}",
                        other.type_name()
                    ))
                }
            };
            if is_code {
                replacement = replacement.to_ascii_uppercase();
            }
            let replaced: String = text
                .chars()
                .enumerate()
                .map(|(at, c)| {
                    if at as i64 == index - 1 {
                        replacement
                    } else {
                        c
                    }
                })
                .collect();
            let old = text.len();
            if let Err(message) = slot.recount("Text character assignment", old, replaced.len()) {
                return eval_error(message);
            }
            if let Value::Text(text) | Value::Code(text) = slot.value_mut() {
                *text = replaced;
            }
        }
        _ => unreachable!("read_element_at accepted only arrays and text"),
    }
    Eval::Normal(Value::Empty)
}

/// The element of the array `name`, or the character of the Text, at the
/// 1-based `index`.
pub(crate) fn read_element_at(name: &str, index: i64, stack: &ScopeStack) -> Result<Value, Eval> {
    match stack.lookup(name) {
        Some(Value::Array(items)) => position(index, items.len(), name).map(|at| items[at].clone()),
        Some(Value::Text(text) | Value::Code(text)) => {
            let chars: Vec<char> = text.chars().collect();
            position(index, chars.len(), name).map(|at| Value::Char(chars[at]))
        }
        Some(other) => Err(eval_error(format!(
            "'{name}' is a {}, not an array",
            other.type_name()
        ))),
        None => Err(crate::interpreter::unsupported_error(format!(
            "unbound identifier: {name}"
        ))),
    }
}
