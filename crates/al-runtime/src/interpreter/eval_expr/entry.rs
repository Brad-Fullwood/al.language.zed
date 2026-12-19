//! The expression dispatcher: `eval_expr` walks a `tree_sitter::Node` down to
//! the evaluator for its grammar kind, and `eval_expr_inner` holds that
//! per-kind match: literals, identifiers, and the wrappers that route to the
//! other files in this module.

use al_syntax::IdentifierText;
use tree_sitter::Node;

use crate::interpreter::dispatch::workspace_procedure::declares_procedure;
use crate::interpreter::dispatch::{supports_global_builtin, DispatchCtx};
use crate::interpreter::error_info;
use crate::interpreter::eval_stmt::eval_call_parts;
use crate::interpreter::indexing;
use crate::interpreter::records;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::{Decimal, Value};

use super::assignment_chain::eval_expression_node;
use super::helpers::{named_child, utf8_text};
use super::literals::{
    eval_date_literal, eval_datetime_literal, eval_set_literal, eval_time_literal,
    int_literal_value, unescape_al_string,
};
use super::member_access::eval_postfix;
use super::operators::eval_unary;

pub fn eval_expr(
    node: Node<'_>,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    // Expression evaluation recurses per AST nesting level. About 400 nested
    // parentheses overflow a 2 MiB worker stack, so mirror eval_stmt's guard.
    if !stack.enter_expr() {
        return Eval::Error(crate::interpreter::unsupported_info(format!(
            "expression nesting deeper than {} levels, counted over the whole call chain",
            crate::interpreter::scope::MAX_EXPR_DEPTH
        )));
    }
    let result = eval_expr_inner(node, source, stack, ctx);
    stack.exit_expr();
    record_condition_trace(node, &result, ctx);
    result
}

/// Attach a source-ordered Boolean-condition trace to an evaluated syntax node
/// while dynamic coverage is tracing a decision.
///
/// Logical chains install their precise combined trace in
/// `eval_expression_node`. This fallback propagates that trace through
/// transparent grammar wrappers; genuinely atomic Boolean values (a variable,
/// literal, comparison, field access, or Boolean-returning call) become one
/// condition. Procedure-call internals are intentionally not exposed as
/// conditions of the caller's decision.
fn record_condition_trace(node: Node<'_>, result: &Eval, ctx: &mut DispatchCtx) {
    if !ctx.cov_condition_trace_active() || ctx.cov_expression_trace(node).is_some() {
        return;
    }
    let Eval::Normal(Value::Boolean(outcome)) = result else {
        return;
    };

    let transparent = match node.kind() {
        "expression"
        | "parenthesized_expression"
        | "primary_expression"
        | "case_label_expression" => true,
        "unary_expression" => true,
        "postfix_expression" => !crate::interpreter::eval_stmt::is_call_postfix(node),
        _ => false,
    };
    let inherited = transparent.then(|| {
        let mut cursor = node.walk();
        let trace = node
            .named_children(&mut cursor)
            .find_map(|child| ctx.cov_expression_trace(child));
        trace
    });
    ctx.cov_set_expression_trace(node, inherited.flatten().unwrap_or_else(|| vec![*outcome]));
}

fn eval_expr_inner(
    node: Node<'_>,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    match node.kind() {
        // Literals: the grammar's kinds are `integer`, `decimal` and `string`.
        "integer" => match utf8_text(node, source) {
            Some(t) => match int_literal_value(t) {
                Some(v) => Eval::Normal(v),
                None => Eval::Error(error_info(format!("malformed integer literal: {t}"))),
            },
            None => Eval::Error(error_info("invalid integer literal text")),
        },
        "decimal" => match utf8_text(node, source).and_then(|t| t.parse::<Decimal>().ok()) {
            Some(n) => Eval::Normal(Value::Decimal(n)),
            None => Eval::Error(error_info("malformed decimal literal")),
        },
        // Date / Time / DateTime literals — `20240701D`, `063030T`. The
        // lexer tokenises these; evaluation maps them onto the day/ms carriers.
        "date_literal" => eval_date_literal(node, source),
        "time_literal" => eval_time_literal(node, source),
        "datetime_literal" => eval_datetime_literal(node, source),
        "string" | "verbatim_string" => {
            let text = utf8_text(node, source).unwrap_or("");
            Eval::Normal(Value::Text(unescape_al_string(text)))
        }
        // The AL grammar uses `expression` as the binary expression node:
        //   expression = unary_expression (binary_operator unary_expression)*
        // When there are 3+ named children, it's a binary (or assignment) expression.
        // When there is 1 named child, it's a transparent wrapper.
        "expression" => eval_expression_node(node, source, stack, ctx),
        // A postfix_expression is a call (`Foo(args)`, `Recv.Proc(args)`), a
        // scope-qualified enum access (`"Enum"::Member`), a record field read
        // (`Rec."Field"`), or a transparent wrapper around a primary_expression.
        // Calls and record reads need the dispatch context; scope access yields
        // an Option value; everything else unwraps.
        "postfix_expression" => eval_postfix(node, source, stack, ctx),
        // A case label holding an operator (`Points >= 1000:` under
        // `case true of`) is a binary expression; only its first operand was
        // evaluated, so every such label compared `Points` with `true`.
        "case_label_expression" if node.named_child_count() > 1 => {
            eval_expression_node(node, source, stack, ctx)
        }
        "parenthesized_expression" | "primary_expression" | "case_label_expression" => {
            match named_child(node, 0) {
                Some(inner) => eval_expr(inner, source, stack, ctx),
                None => Eval::Error(error_info("empty expression wrapper")),
            }
        }
        // In expression position the grammar's lossless generic bracket block
        // is an AL set literal (`[A, B, Low .. High]`). Evaluate each top-level
        // member as an ordinary expression so calls, enum scopes, variables,
        // and ranges use exactly the same semantics as expressions elsewhere.
        "bracketed_block" => eval_set_literal(node, source, stack, ctx),
        "identifier" | "name" => match utf8_text(node, source) {
            Some(name) => {
                // `true` and `false` parse as names.
                match name.to_ascii_lowercase().as_str() {
                    "true" => return Eval::Normal(Value::Boolean(true)),
                    "false" => return Eval::Normal(Value::Boolean(false)),
                    _ => {}
                }
                // Declarations bind `"My Limit"` as `My Limit`.
                let name = name.unquote_identifier();
                let name = name.as_ref();
                eval_name(name, source, stack, ctx).unwrap_or_else(|| {
                    crate::interpreter::unsupported_error(format!("unbound identifier: {name}"))
                })
            }
            None => Eval::Error(error_info("invalid identifier text")),
        },
        // A variable, parameter or field named `Value`, `Code`, `Page` or
        // another object or type word parses as a keyword node. It reads as
        // a name when something binds it: `Page.RunModal` and `Database::X`
        // receivers are handled before they reach here.
        "object_keyword" | "type_keyword" => {
            let name = utf8_text(node, source).unwrap_or_default();
            eval_name(name, source, stack, ctx).unwrap_or_else(|| {
                crate::interpreter::unsupported_error(format!(
                    "the expression kind {}",
                    node.kind()
                ))
            })
        }
        "unary_expression" => eval_unary(node, source, stack, ctx),
        // `-1:` or `-2.5:` in a case: the grammar makes a label with a leading
        // minus one token, so its text is evaluated as an expression.
        "signed_case_label" => {
            let text = utf8_text(node, source).unwrap_or_default().trim();
            match indexing::eval_standalone_expression(text, stack, ctx) {
                Ok(value) => Eval::Normal(value),
                Err(error) => error,
            }
        }
        // Anything else: signal a clear error rather than silently
        // returning a default — failing loud is better than failing wrong.
        other => crate::interpreter::unsupported_error(format!("the expression kind {other}")),
    }
}

/// The value of the bare name `name`, in the order `al_syntax::binding`
/// describes: a variable, a procedure of the object, a field of the implicit
/// record, then a method of that record or a global builtin. A procedure,
/// method or builtin is called without arguments.
fn eval_name(
    name: &str,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Option<Eval> {
    // A codeunit read as a value is about to be copied: assigned, passed
    // or returned. It gets its instance now, so the copy shares the
    // variable's globals the way a copy made after its first call does.
    let unstarted = matches!(
        stack.lookup(name),
        Some(Value::Codeunit {
            object_name,
            instance: None,
            ..
        }) if !object_name.is_empty()
    );
    if unstarted {
        if let Some(Value::Codeunit { instance, .. }) = stack.lookup_mut(name) {
            ctx.next_codeunit_instance += 1;
            *instance = Some(ctx.next_codeunit_instance);
        }
    }
    if let Some(value) = stack.lookup(name) {
        return Some(Eval::Normal(value.clone()));
    }
    if !declares_procedure(name, stack, ctx) {
        if let Some(field) = records::implicit_field_get(name, stack, ctx) {
            return Some(field);
        }
        let record_method = stack.top().is_some_and(|frame| frame.implicit_record)
            && records::supports_record_method(name);
        if !record_method && !supports_global_builtin(name) {
            return None;
        }
    }
    Some(eval_call_parts(None, name, None, source, stack, ctx))
}
