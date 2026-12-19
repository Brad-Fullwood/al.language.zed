//! The single entry point for a procedure call, and the order it tries.
//!
//! A call on a receiver tries the stub catalog of that codeunit, then table
//! and workspace procedures. A bare call tries the inline builtins, then the
//! procedures of the running object. A stub catalog answers only a call on its
//! own codeunit, so a bare `Clear(X)` is the builtin, and a workspace
//! procedure named like a builtin still runs when called on its object.

use crate::interpreter::eval_error;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::Value;
use crate::stubs;
use al_syntax::IdentifierText;

use super::datetime::{
    builtin_calcdate, builtin_createdatetime, builtin_date2dmy, builtin_date2dwy, builtin_dmy2date,
    builtin_dt2date, builtin_dt2time, builtin_workdate, clock_current_datetime, clock_time,
    clock_today,
};
use super::dialog::{builtin_error, formatted_dialog_text};
use super::numeric::{
    builtin_abs, builtin_arraylen, builtin_extreme, builtin_power, builtin_round,
};
use super::random::{builtin_random, builtin_randomize};
use super::render::{builtin_format, builtin_strsubstno, render_value};
use super::text::{
    builtin_convertstr, builtin_copystr, builtin_delchr, builtin_delstr, builtin_evaluate,
    builtin_incstr, builtin_indexof, builtin_lowercase, builtin_maxstrlen, builtin_padstr,
    builtin_selectstr, builtin_strlen, builtin_strpos, builtin_uppercase,
};
use super::workspace_procedure::{declares_procedure, dispatch_workspace_procedure};
use super::DispatchCtx;

/// Resolve and execute a procedure call.
///
/// `receiver` is the optional object qualifier (e.g. `"Assert"` for
/// `Assert.AreEqual(...)`). `procedure` is the bare procedure name.
/// `args` are already-evaluated positional arguments.
///
/// Returns `Eval::Normal` on success, `Eval::Error` on failure. Never panics.
pub fn dispatch_call(
    receiver: Option<&str>,
    procedure: &str,
    args: Vec<Value>,
    ctx: &mut DispatchCtx,
) -> Eval {
    let mut stack = ScopeStack::new();
    let statement = std::mem::take(&mut ctx.stmt_position);
    dispatch_call_scoped(receiver, procedure, args, statement, &mut stack, ctx)
}

/// Resolve a call against the active interpreter scope.
///
/// Preserving the stack is required for same-codeunit procedure calls and test
/// handlers to observe the codeunit's object-level globals. The public
/// [`dispatch_call`] wrapper intentionally starts an empty scope for isolated
/// builtin/stub tests. `statement` says the call is a statement of its own,
/// where a try method lets its error reach the caller. Every caller passes it,
/// so no call path can lose it.
pub(crate) fn dispatch_call_scoped(
    receiver: Option<&str>,
    procedure: &str,
    args: Vec<Value>,
    statement: bool,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    // Clear any var-parameter write-backs left over from a previous call so
    // builtins and non-workspace calls (which never populate it) leave the
    // channel empty for the caller to observe.
    ctx.var_writebacks.clear();
    // The flag never leaks into a callee's body.
    ctx.stmt_position = false;
    // The codeunit instance a variable's call is made on; only a workspace
    // procedure of that codeunit uses it, never a stub or builtin.
    let instance = ctx.pending_instance.take();
    // An enum variable never assigned carries only its ordinal; name it
    // before any builtin or stub shows it.
    let args = if args
        .iter()
        .any(|arg| matches!(arg, Value::Option { member, .. } if member.is_empty()))
    {
        crate::interpreter::enums::with_member_names(args, ctx)
    } else {
        args
    };
    // Format, StrSubstNo, Message, Error and Confirm show the caption of an
    // Option or enum value.
    let builtin = receiver.is_none()
        && supports_global_builtin(procedure)
        && !declares_procedure(procedure, stack, ctx);
    let args = if builtin && args.iter().any(|arg| matches!(arg, Value::Option { .. })) {
        match crate::interpreter::enums::with_captions(procedure, args, ctx) {
            Ok(args) => args,
            Err(construct) => return crate::interpreter::unsupported_error(construct),
        }
    } else {
        args
    };
    if let Some(recv) = receiver {
        if stubs::is_context_member(recv, procedure) {
            return dispatch_stub_with_context(recv, procedure, &args, ctx);
        }
        if let Some(stub_fn) = stubs::resolve(recv, procedure) {
            return stub_fn(&args);
        }
    }
    // Global builtins must never hijack an explicitly-qualified workspace
    // method with the same name (for example `Helper.Format(...)`), nor a
    // procedure of the calling object.
    if builtin {
        match procedure.to_ascii_lowercase().as_str() {
            "error" => return builtin_error(&args),
            "message" => {
                if let Some((object, handler)) = ctx.test_handlers.message.clone() {
                    if args.is_empty() {
                        return eval_error("Message requires a message argument");
                    }
                    let message = match formatted_dialog_text(&args) {
                        Ok(message) => message,
                        Err(error) => return eval_error(error),
                    };
                    ctx.handlers_called.insert(handler.identifier_key());
                    let result = dispatch_workspace_procedure(
                        Some(&object),
                        &handler,
                        vec![Value::Text(message)],
                        stack,
                        ctx,
                    );
                    ctx.var_writebacks.clear();
                    return result;
                }
                return eval_error(
                    "Message requires a configured [MessageHandler] in the local test runtime",
                );
            }
            "confirm" => {
                if let Some((object, handler)) = ctx.test_handlers.confirm.clone() {
                    if args.is_empty() {
                        return eval_error("Confirm requires a question argument");
                    }
                    // BC passes the question unformatted and starts Reply at the
                    // Default argument.
                    let question = render_value(&args[0]);
                    let default_reply = match args.get(1) {
                        Some(Value::Boolean(reply)) => *reply,
                        _ => false,
                    };
                    ctx.handlers_called.insert(handler.identifier_key());
                    let result = dispatch_workspace_procedure(
                        Some(&object),
                        &handler,
                        vec![Value::Text(question), Value::Boolean(default_reply)],
                        stack,
                        ctx,
                    );
                    if result.is_error() {
                        return result;
                    }
                    let reply = ctx
                        .var_writebacks
                        .iter()
                        .find(|(index, _)| *index == 1)
                        .and_then(|(_, value)| match value {
                            Value::Boolean(reply) => Some(*reply),
                            _ => None,
                        })
                        .unwrap_or(default_reply);
                    ctx.var_writebacks.clear();
                    return Eval::Normal(Value::Boolean(reply));
                }
                return eval_error(
                    "Confirm requires a configured [ConfirmHandler] in the local test runtime",
                );
            }
            "strmenu" => {
                if args.is_empty() {
                    return eval_error("StrMenu requires a menu-options argument");
                }
                let default_choice = args
                    .get(1)
                    .and_then(|value| match value {
                        Value::Integer(choice) => Some(*choice),
                        _ => None,
                    })
                    .unwrap_or(0);
                if let Some((object, handler)) = ctx.test_handlers.str_menu.clone() {
                    let options = args.first().map(render_value).unwrap_or_default();
                    let instruction = args.get(2).map(render_value).unwrap_or_default();
                    ctx.handlers_called.insert(handler.identifier_key());
                    let result = dispatch_workspace_procedure(
                        Some(&object),
                        &handler,
                        vec![
                            Value::Text(options),
                            Value::Integer(default_choice),
                            Value::Text(instruction),
                        ],
                        stack,
                        ctx,
                    );
                    if result.is_error() {
                        return result;
                    }
                    let choice = ctx
                        .var_writebacks
                        .iter()
                        .find(|(index, _)| *index == 1)
                        .and_then(|(_, value)| match value {
                            Value::Integer(choice) => Some(*choice),
                            _ => None,
                        })
                        .unwrap_or(default_choice);
                    ctx.var_writebacks.clear();
                    return Eval::Normal(Value::Integer(choice));
                }
                return eval_error(
                    "StrMenu requires a configured [StrMenuHandler] in the local test runtime",
                );
            }
            "hyperlink" => {
                if let Some((object, handler)) = ctx.test_handlers.hyperlink.clone() {
                    if args.is_empty() {
                        return eval_error("Hyperlink requires a link argument");
                    }
                    let link = args.first().map(render_value).unwrap_or_default();
                    ctx.handlers_called.insert(handler.identifier_key());
                    let result = dispatch_workspace_procedure(
                        Some(&object),
                        &handler,
                        vec![Value::Text(link)],
                        stack,
                        ctx,
                    );
                    ctx.var_writebacks.clear();
                    return result;
                }
                return eval_error(
                    "Hyperlink requires a configured [HyperlinkHandler] in the local test runtime",
                );
            }
            "strsubstno" => return builtin_strsubstno(&args),
            "format" => return builtin_format(&args),
            "strlen" => return builtin_strlen(&args),
            "copystr" => return builtin_copystr(&args),
            "lowercase" => return builtin_lowercase(&args),
            "uppercase" => return builtin_uppercase(&args),
            "indexof" => return builtin_indexof(&args),
            "maxstrlen" => return builtin_maxstrlen(&args),
            "createdatetime" => return builtin_createdatetime(&args),
            "currentdatetime" => return Eval::Normal(Value::DateTime(clock_current_datetime())),
            "globallanguage" | "windowslanguage" => {
                return if args.is_empty() {
                    Eval::Normal(Value::Integer(1033))
                } else {
                    crate::interpreter::unsupported_error("changing the session language (local formatting and captions use English, 1033)")
                };
            }
            "closingdate" => {
                return match args.as_slice() {
                    [Value::Date(d) | Value::ClosingDate(d)] if *d != 0 => {
                        Eval::Normal(Value::ClosingDate(*d))
                    }
                    _ => {
                        crate::interpreter::unsupported_error("ClosingDate without a defined Date")
                    }
                }
            }
            "today" => return Eval::Normal(Value::Date(clock_today())),
            "time" => return Eval::Normal(Value::Time(clock_time())),
            "abs" => return builtin_abs(&args),
            "round" => return builtin_round(&args),
            "power" => return builtin_power(&args),
            "strpos" => return builtin_strpos(&args),
            "delchr" => return builtin_delchr(&args),
            "convertstr" => return builtin_convertstr(&args),
            "padstr" => return builtin_padstr(&args),
            "selectstr" => return builtin_selectstr(&args),
            "incstr" => return builtin_incstr(&args),
            "date2dmy" => return builtin_date2dmy(&args),
            "date2dwy" => return builtin_date2dwy(&args),
            "calcdate" => return builtin_calcdate(&args),
            "delstr" => return builtin_delstr(&args),
            "maximum" => return builtin_extreme(&args, true),
            "minimum" => return builtin_extreme(&args, false),
            "arraylen" => return builtin_arraylen(&args),
            "createguid" if args.is_empty() => return crate::stubs::any::guid_value(&args),
            "isnullguid" => {
                return match args.as_slice() {
                    [Value::Guid(guid)] => Eval::Normal(Value::Boolean(
                        guid.chars().all(|c| matches!(c, '0' | '-' | '{' | '}')),
                    )),
                    _ => eval_error("IsNullGuid expects a Guid"),
                }
            }
            "evaluate" if matches!(args.first(), Some(Value::Option { .. })) => {
                let text = match args.get(1) {
                    Some(Value::Text(t) | Value::Code(t)) => t.clone(),
                    _ => return eval_error("Evaluate expects Text as its second argument"),
                };
                return match crate::interpreter::enums::evaluate_option(ctx, &args[0], &text) {
                    Ok(Some(value)) => {
                        ctx.var_writebacks.clear();
                        ctx.var_writebacks.push((0, value));
                        Eval::Normal(Value::Boolean(true))
                    }
                    Ok(None) if statement => {
                        match crate::interpreter::enums::evaluate_option_failure(
                            ctx, &args[0], &text,
                        ) {
                            Ok(message) => {
                                crate::interpreter::coded_error(message, "InvalidOptionString")
                            }
                            Err(construct) => crate::interpreter::unsupported_error(construct),
                        }
                    }
                    Ok(None) => Eval::Normal(Value::Boolean(false)),
                    Err(construct) => crate::interpreter::unsupported_error(construct),
                };
            }
            "evaluate" => {
                if let Some(date) = super::datetime::relative_date(&args, ctx) {
                    ctx.var_writebacks.clear();
                    ctx.var_writebacks.push((0, Value::Date(date)));
                    return Eval::Normal(Value::Boolean(true));
                }
                // A failed Evaluate as a statement is a runtime error in BC;
                // in an expression (`if Evaluate(...)`) it is `false`.
                return match builtin_evaluate(&args) {
                    Ok((true, Some(value))) => {
                        ctx.var_writebacks.clear();
                        ctx.var_writebacks.push((0, value));
                        Eval::Normal(Value::Boolean(true))
                    }
                    // Server rows evaluate.int.bad.stmt, evaluate.int.decimal,
                    // evaluate.bool.bad and evaluate.date.bad (builtins_server.txt).
                    Ok(_) if statement => crate::interpreter::coded_error(
                        super::evaluate::failure_text(
                            &args[0],
                            match &args[1] {
                                Value::Text(t) | Value::Code(t) => t.as_str(),
                                _ => "",
                            },
                        ),
                        "Evaluate",
                    ),
                    Ok(_) => Eval::Normal(Value::Boolean(false)),
                    Err(Eval::Error(e)) if !statement && e.code.as_deref() == Some("Evaluate") => {
                        Eval::Normal(Value::Boolean(false))
                    }
                    Err(error) => error,
                };
            }
            "dmy2date" => return builtin_dmy2date(&args, ctx),
            "dt2date" => return builtin_dt2date(&args),
            "dt2time" => return builtin_dt2time(&args),
            "workdate" => return builtin_workdate(&args, ctx),
            "random" => return builtin_random(&args, ctx),
            "randomize" => return builtin_randomize(&args, ctx),
            "getlasterrortext" => {
                if !args.is_empty() {
                    return eval_error("GetLastErrorText expects no arguments");
                }
                let text = ctx
                    .last_error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_default();
                return Eval::Normal(Value::Text(text));
            }
            "getlasterrorcode" => {
                if !args.is_empty() {
                    return eval_error("GetLastErrorCode expects no arguments");
                }
                return match &ctx.last_error {
                    None => Eval::Normal(Value::Text(String::new())),
                    Some(error) => match &error.code {
                        Some(code) => Eval::Normal(Value::Text(code.clone())),
                        None => crate::interpreter::unsupported_error(format!(
                            "GetLastErrorCode of an error whose server code the local runtime \
                             does not know: {}",
                            error.message
                        )),
                    },
                };
            }
            "clearlasterror" => {
                if !args.is_empty() {
                    return eval_error("ClearLastError expects no arguments");
                }
                ctx.last_error = None;
                return Eval::Normal(Value::Empty);
            }
            "clear" => {
                let [value] = args.as_slice() else {
                    return eval_error("Clear expects one variable");
                };
                return match cleared(value, ctx) {
                    Ok(value) => {
                        ctx.var_writebacks.push((0, value));
                        Eval::Normal(Value::Empty)
                    }
                    // `cleared` fails only on a type the runtime does not model.
                    Err(error) => crate::interpreter::unsupported_error(error),
                };
            }
            _ => {}
        }
    }

    // A `[TryFunction]` catches errors only where its value is used.
    ctx.pending_call_statement = Some(statement);
    let result =
        match super::table_code::dispatch_table_procedure(receiver, procedure, args, stack, ctx) {
            Ok(result) => result,
            Err(args) => {
                ctx.pending_instance = instance;
                dispatch_workspace_procedure(receiver, procedure, args, stack, ctx)
            }
        };
    ctx.pending_call_statement = None;
    result
}

/// The value `Clear` leaves in a variable that holds `value`: its type's
/// default. A record gets a new view, so its fields, filters and the table's
/// globals go and the rows stay. A temporary record's rows go with its old
/// view: Learn does not say whether Clear keeps them. A codeunit variable
/// drops its instance ("only the reference to the codeunit is deleted"), and a
/// JSON variable refers to a new empty node.
fn cleared(value: &Value, ctx: &mut DispatchCtx) -> Result<Value, String> {
    Ok(match value {
        Value::Integer(_) => Value::Integer(0),
        Value::BigInteger(_) => Value::BigInteger(0),
        Value::Decimal(_) => Value::Decimal(Default::default()),
        Value::Boolean(_) => Value::Boolean(false),
        Value::Char(_) => Value::Char('\0'),
        Value::Text(_) => Value::Text(String::new()),
        Value::Code(_) => Value::Code(String::new()),
        Value::TextBuilder(_) => Value::text_builder(String::new()),
        Value::Date(_) | Value::ClosingDate(_) => Value::Date(0),
        Value::DateFormula(_) => Value::DateFormula(String::new()),
        Value::Time(_) | Value::UndefinedTime => Value::UndefinedTime,
        Value::DateTime(_) => Value::DateTime(0),
        Value::Duration(_) => Value::Duration(0),
        Value::Guid(_) => Value::default_for("guid").unwrap_or(Value::Null),
        // An enum or option at ordinal 0, named when it is shown.
        Value::Option { type_name, .. } => Value::Option {
            type_name: type_name.clone(),
            member: String::new(),
            ordinal: 0,
        },
        Value::Json(json) => crate::interpreter::json::cleared(json.kind),
        Value::Record(record) => {
            if let Some(handle) = record.handle {
                ctx.record_globals.remove(&handle);
            }
            Value::Record(crate::interpreter::value::RecordValue {
                handle: None,
                ..record.clone()
            })
        }
        // A cleared interface variable holds no codeunit. A cleared
        // codeunit variable is a new instance of its codeunit.
        Value::Codeunit {
            object_name,
            interface,
            ..
        } => Value::Codeunit {
            object_name: if interface.is_some() {
                String::new()
            } else {
                object_name.clone()
            },
            instance: None,
            interface: interface.clone(),
        },
        Value::Variant(_) => Value::Variant(Box::new(Value::Null)),
        // List and Dictionary are references: the variable gets new empty
        // contents, and copies keep the old ones.
        Value::List(list) => Value::List(list.emptied()),
        Value::Dict(dict) => Value::Dict(dict.emptied()),
        Value::Blob(_) => Value::Blob(Vec::new()),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| cleared(item, ctx))
                .collect::<Result<_, _>>()?,
        ),
        Value::Null | Value::Empty => value.clone(),
        other => return Err(format!("Clear of a {} value", other.type_name())),
    })
}

/// Run a stub member that reads the interpreter context, which a context-free
/// [`stubs::StubFn`] cannot. `stubs::is_context_member` decides membership, so
/// an unmatched name here means the two lists drifted apart.
fn dispatch_stub_with_context(
    receiver: &str,
    procedure: &str,
    args: &[Value],
    ctx: &mut DispatchCtx,
) -> Eval {
    if procedure.eq_ignore_ascii_case("ExpectedError") {
        return crate::stubs::library_assert::expected_error(args, ctx.last_error.as_ref());
    }
    // `Dequeue(var Value)` and `Peek(var Value, Index)` store the value in the
    // variable argument. The stub returns it and this call writes it to
    // argument 0. The one-argument `Peek(Index)` form returns it as a value.
    let var_form = procedure.eq_ignore_ascii_case("Dequeue")
        || (procedure.eq_ignore_ascii_case("Peek") && args.len() == 2);
    if let Some(stub_fn) = crate::stubs::resolve(receiver, procedure) {
        return match stub_fn(args) {
            Eval::Normal(value) if var_form => {
                ctx.var_writebacks.push((0, value));
                Eval::Normal(Value::Empty)
            }
            other => other,
        };
    }
    crate::interpreter::unsupported_error(format!(
        "the member '{receiver}.{procedure}', listed as context-aware with no implementation"
    ))
}

/// The global builtins the dispatch runs, lower case.
pub const GLOBAL_BUILTINS: &[&str] = &[
    "error",
    "message",
    "confirm",
    "strmenu",
    "hyperlink",
    "strsubstno",
    "format",
    "strlen",
    "copystr",
    "lowercase",
    "uppercase",
    "indexof",
    "maxstrlen",
    "createdatetime",
    "currentdatetime",
    "closingdate",
    "globallanguage",
    "windowslanguage",
    "today",
    "time",
    "abs",
    "round",
    "power",
    "strpos",
    "delchr",
    "convertstr",
    "padstr",
    "selectstr",
    "incstr",
    "date2dmy",
    "date2dwy",
    "calcdate",
    "delstr",
    "maximum",
    "minimum",
    "arraylen",
    "createguid",
    "isnullguid",
    "evaluate",
    "dmy2date",
    "dt2date",
    "dt2time",
    "workdate",
    "random",
    "randomize",
    "getlasterrortext",
    "getlasterrorcode",
    "clearlasterror",
    "clear",
];

/// True when `name` is a global (receiver-less) builtin the interpreter
/// implements natively — the single source of truth shared with the al-test
/// router: bare global calls to any *other* name have no local implementation
/// and must route to live BC. Every name listed here has a matching arm in
/// `dispatch_call_scoped`; a unit test pins the agreement.
pub fn supports_global_builtin(name: &str) -> bool {
    GLOBAL_BUILTINS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::interpreter::value::ErrorInfo;
    use crate::test_support::MockSource as Workspace;

    use crate::interpreter::dispatch::test_support::{ctx, error_of, ok};

    /// Clear of a value the runtime does not model is a local gap, which
    /// `asserterror` and try methods let through.
    #[test]
    fn clear_of_an_unmodelled_value_is_a_tagged_gap() {
        let mut ctx = ctx();
        let error = error_of(dispatch_call(
            None,
            "Clear",
            vec![Value::ErrorInfo(Box::new(crate::interpreter::error_info(
                "x",
            )))],
            &mut ctx,
        ));
        assert_eq!(
            error.error_type.as_deref(),
            Some(crate::interpreter::value::ERROR_TYPE_UNSUPPORTED),
            "{}",
            error.message
        );
    }

    #[test]
    fn stub_routed_library_assert_are_equal() {
        let mut ctx = ctx();
        let result = dispatch_call(
            Some("Library Assert"),
            "AreEqual",
            vec![Value::Integer(1), Value::Integer(1)],
            &mut ctx,
        );
        assert!(
            matches!(result, Eval::Normal(_)),
            "Expected Normal, got {:?}",
            result
        );
    }

    #[test]
    fn stub_routed_library_assert_are_equal_fail() {
        let mut ctx = ctx();
        let result = dispatch_call(
            Some("Library Assert"),
            "AreEqual",
            vec![Value::Integer(1), Value::Integer(2)],
            &mut ctx,
        );
        let e = error_of(result);
        assert!(
            e.message.contains("expected"),
            "expected message containing 'expected', got: {}",
            e.message
        );
    }

    #[test]
    fn unknown_procedure_returns_descriptive_error() {
        let mut ctx = ctx();
        let result = dispatch_call(None, "CompletelyUnknownProc", vec![], &mut ctx);
        let e = error_of(result);
        assert!(
            e.message.contains("CompletelyUnknownProc"),
            "expected procedure name in error, got: {}",
            e.message
        );
        assert!(
            e.message.contains("not found"),
            "expected 'not found' in error, got: {}",
            e.message
        );
    }

    #[test]
    fn explicit_workspace_receiver_is_not_hijacked_by_builtin_name() {
        let ws = Arc::new(Workspace::new());
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/BuiltinCollision.al"),
            r#"codeunit 50998 "Builtin Collision"
{
    procedure Format(): Text
    begin
        exit('workspace method');
    end;
}"#
            .to_string(),
        );
        let mut ctx = DispatchCtx::new_pure(ws);

        let result = dispatch_call(Some("Builtin Collision"), "Format", vec![], &mut ctx);
        assert_eq!(ok(result), Value::Text("workspace method".to_string()));
    }

    #[test]
    fn every_supported_global_builtin_dispatches_without_procedure_not_found() {
        // The router's safe-list and the dispatch catalog share
        // `supports_global_builtin`; this pins that every listed name actually
        // has a dispatch arm (a zero-argument call may fail its own argument
        // validation, but must never fall through to "procedure not found").
        let names = [
            "Error",
            "Message",
            "Confirm",
            "StrMenu",
            "Hyperlink",
            "StrSubstNo",
            "Format",
            "StrLen",
            "CopyStr",
            "LowerCase",
            "UpperCase",
            "IndexOf",
            "MaxStrLen",
            "CreateDateTime",
            "CurrentDateTime",
            "ClosingDate",
            "GlobalLanguage",
            "WindowsLanguage",
            "Today",
            "Time",
            "Abs",
            "Round",
            "Power",
            "StrPos",
            "DelChr",
            "ConvertStr",
            "PadStr",
            "SelectStr",
            "IncStr",
            "Date2DMY",
            "Date2DWY",
            "CalcDate",
            "DelStr",
            "Maximum",
            "Minimum",
            "ArrayLen",
            "CreateGuid",
            "IsNullGuid",
            "Evaluate",
            "DMY2Date",
            "DT2Date",
            "DT2Time",
            "WorkDate",
            "Random",
            "Randomize",
            "GetLastErrorText",
            "GetLastErrorCode",
            "ClearLastError",
            "Clear",
        ];
        for name in names {
            assert!(
                supports_global_builtin(name),
                "{name} must be in the shared safe-list"
            );
            let mut ctx = ctx();
            let result = dispatch_call(None, name, vec![], &mut ctx);
            if let Eval::Error(e) = &result {
                assert!(
                    !e.message.contains("procedure not found"),
                    "{name} must dispatch to a builtin, got: {}",
                    e.message
                );
            }
        }
        assert!(
            !supports_global_builtin("CompanyName"),
            "unimplemented globals must stay off the safe-list"
        );
        assert!(!supports_global_builtin("ApplicationPath"));
    }

    #[test]
    fn get_last_error_text_reads_and_clears() {
        let mut ctx = ctx();
        ctx.last_error = Some(ErrorInfo {
            message: "boom".into(),
            error_type: None,
            source: None,
            code: None,
        });
        assert_eq!(
            ok(dispatch_call(None, "GetLastErrorText", vec![], &mut ctx)),
            Value::Text("boom".into())
        );
        assert!(matches!(
            dispatch_call(None, "ClearLastError", vec![], &mut ctx),
            Eval::Normal(_)
        ));
        assert_eq!(
            ok(dispatch_call(None, "GetLastErrorText", vec![], &mut ctx)),
            Value::Text(String::new())
        );
    }
}
