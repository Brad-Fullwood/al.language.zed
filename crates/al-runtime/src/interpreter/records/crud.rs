//! Record CRUD and find methods: `Init`, `Insert`, `Modify`, `Delete`, `Get`,
//! `SetRange`, `SetFilter`, `FindSet`/`FindFirst`/`FindLast`/`Find`/`Next`,
//! `Count`, `IsEmpty`, `Reset`, `SetCurrentKey`, `DeleteAll` and `Rename`.
//!
//! [`dispatch_record_method`] routes a `Rec.Method(args)` call. A write
//! (`Insert`/`Modify`/`Delete`) goes through [`write_with_table_code`], which
//! raises the table's `OnBefore`/`OnAfter` events and runs its trigger before
//! and after the write, the way Business Central does.

use std::sync::Arc;

use tree_sitter::Node;

use crate::interpreter::dispatch::DispatchCtx;
use crate::interpreter::eval_error;
use crate::interpreter::eval_expr::eval_expr;
use crate::interpreter::eval_stmt::arg_expr_nodes;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::Value;
use crate::mock::record::{FieldNo, RecordView};

use super::field_access::{record_value_on, x_rec_of};
use super::helpers::{node_text, optional_boolean, render_filter_value, require_no_args};
use super::messages;
use super::relations::{RelationIndex, RenameCascade};
use super::store::{ensure_store, records_disabled_error, records_enabled, RecordStore, TableRef};
use super::validate::{
    dispatch_calcfields, dispatch_calcsums, dispatch_modifyall, dispatch_testfield,
    dispatch_validate, next_walks_snapshot, refresh_flow_filter_values,
};

/// The record methods the dispatch runs, lower case.
pub const RECORD_METHODS: &[&str] = &[
    "init",
    "insert",
    "modify",
    "delete",
    "get",
    "setrange",
    "setfilter",
    "getfilter",
    "getfilters",
    "mark",
    "markedonly",
    "copy",
    "transferfields",
    "findset",
    "findfirst",
    "findlast",
    "find",
    "next",
    "count",
    "countapprox",
    "isempty",
    "reset",
    "setcurrentkey",
    "deleteall",
    "calcfields",
    "calcsums",
    "modifyall",
    "ascending",
    "rename",
    "testfield",
    "validate",
    "istemporary",
    "tablecaption",
    "tablename",
    "fieldcaption",
    "fieldno",
    "fielderror",
];

/// True if `method` is a record API method implemented by the local runtime.
///
/// The test router consumes this same capability predicate so classification
/// cannot drift from execution support.
pub fn supports_record_method(method: &str) -> bool {
    RECORD_METHODS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(method))
}

/// Execute a record-API method call (`Rec.Method(args)`).
///
/// `table` names the receiver record variable's backing store and `handle`
/// identifies that variable's own view (filters/cursor/buffer) over it.
/// `args_node` is the call's `argument_list` (so field-reference arguments —
/// e.g. the first arg of `SetRange` — can be read as field names rather than
/// evaluated as variables).
pub(crate) fn dispatch_record_method(
    table: &TableRef,
    handle: u64,
    method: &str,
    args_node: Option<Node<'_>>,
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    // Consume the statement-position marker before any nested evaluation:
    // a statement-position `Get`/`Find*` miss is a runtime error in BC, an
    // expression-position one returns false.
    let stmt_position = std::mem::take(&mut ctx.stmt_position);
    if !records_enabled(ctx) {
        return records_disabled_error();
    }
    let nodes: Vec<Node> = args_node.map(arg_expr_nodes).unwrap_or_default();
    let lower = method.to_ascii_lowercase();

    // A filter on a FlowField tests the value calculated per row, so the
    // methods that read the filters get those values first.
    const READS_FILTERS: [&str; 11] = [
        "findfirst",
        "findlast",
        "findset",
        "find",
        "next",
        "count",
        "countapprox",
        "isempty",
        "deleteall",
        "modifyall",
        "calcsums",
    ];
    // Server rows rec.insert.dup.*: the next database call on this
    // table observes the buffered failure. Buffer and filter edits do not.
    if !ctx.deferred_inserts.is_empty()
        && (READS_FILTERS.contains(&lower.as_str())
            || matches!(
                lower.as_str(),
                "get" | "modify" | "delete" | "rename" | "calcfields" | "insert"
            ))
    {
        let key = table.key();
        if let Some(index) = ctx.deferred_inserts.iter().position(|(t, _)| *t == key) {
            return Eval::Error(ctx.deferred_inserts.remove(index).1);
        }
    }
    // A Next that walks the snapshot of the last Find or Next reads no filter.
    if READS_FILTERS.contains(&lower.as_str())
        && !(lower == "next" && next_walks_snapshot(ctx, table, handle))
    {
        if let Err(error) = refresh_flow_filter_values(ctx, table, handle) {
            return error;
        }
    }

    // CalcFields takes field-name args (not value expressions): evaluate each
    // named FlowField's CalcFormula and write the result into the buffer so a
    // subsequent plain read sees it. Handled before the value-eval loop so the
    // field-name nodes are never evaluated as variables.
    if lower == "calcfields" {
        return dispatch_calcfields(table, handle, &nodes, source, ctx);
    }
    // CalcSums takes field names too, and totals each over the rows the
    // view's filters select, into the buffer.
    if lower == "calcsums" {
        return dispatch_calcsums(table, handle, &nodes, source, ctx);
    }
    if lower == "istemporary" {
        return Eval::Normal(Value::Boolean(table.temp_owner.is_some()));
    }
    if matches!(
        lower.as_str(),
        "tablecaption" | "tablename" | "fieldcaption" | "fieldno" | "fielderror"
    ) {
        return dispatch_names(table, handle, &lower, &nodes, source, stack, ctx);
    }
    // Validate(Field[, Value]): the first argument names a field.
    if lower == "validate" {
        return dispatch_validate(table, handle, &nodes, source, stack, ctx);
    }
    // TestField(Field[, Value]): the first argument names a field.
    if lower == "testfield" {
        return dispatch_testfield(table, handle, &nodes, source, stack, ctx);
    }
    // ModifyAll(Field, Value[, RunTrigger]): the first argument names a field.
    if lower == "modifyall" {
        return dispatch_modifyall(table, handle, &nodes, source, stack, ctx);
    }

    // SetCurrentKey takes only field references. Handle it before the general
    // expression loop so later field arguments are not evaluated as variables.
    if lower == "setcurrentkey" {
        if nodes.is_empty() {
            return eval_error("SetCurrentKey: requires at least one field");
        }
        let key = match ensure_store(ctx, table) {
            Ok(key) => key,
            Err(error) => return crate::interpreter::unsupported_error(error),
        };
        let store = ctx.records.get_mut(&key).expect("store just ensured");
        let mut field_nos = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let name = node_text(*node, source);
            if name.is_empty() {
                return eval_error("SetCurrentKey: field name is empty");
            }
            match store.resolve_field(&name) {
                Ok(field_no) => field_nos.push(field_no),
                Err(error) => return eval_error(format!("SetCurrentKey: {error}")),
            }
        }
        let mut view = store.take_view(handle);
        store.record.set_current_key_in(&mut view, field_nos);
        store.put_view(handle, view);
        return Eval::Normal(Value::Boolean(true));
    }

    // Field-reference methods: arg 0 is a field name (raw text), the rest values.
    let field_methods = matches!(lower.as_str(), "setrange" | "setfilter" | "getfilter");

    // Evaluate the value-bearing argument nodes up front (records store is
    // touched afterwards, so the two mutable borrows of ctx don't overlap).
    let value_start = if field_methods { 1 } else { 0 };
    let mut values: Vec<Value> = Vec::new();
    for n in nodes.iter().skip(value_start) {
        match eval_expr(*n, source, stack, ctx) {
            Eval::Normal(v) => values.push(v),
            Eval::Error(e) => return Eval::Error(e),
            Eval::Exit(v) => return Eval::Exit(v),
            // Expressions can't legally produce break/continue statements.
            cf @ (Eval::Break | Eval::Continue) => return cf,
        }
    }

    if lower == "copy" {
        return copy_record(table, handle, &values, &nodes, source, stack, ctx);
    }

    if lower == "rename" {
        return dispatch_rename(table, handle, values, stmt_position, stack, ctx);
    }

    let write = match lower.as_str() {
        "insert" => Some(RecordWrite::Insert),
        "modify" => Some(RecordWrite::Modify),
        "delete" => Some(RecordWrite::Delete),
        _ => None,
    };
    // Insert(true), Modify(true) and Delete(true) run the table's trigger as
    // table code. The operation itself then runs without triggers.
    let run_trigger = write.is_some() && matches!(values.first(), Some(Value::Boolean(true)));
    if run_trigger {
        values[0] = Value::Boolean(false);
    }
    if lower == "deleteall" {
        let run_trigger = match optional_boolean("DeleteAll", &values) {
            Ok(run_trigger) => run_trigger,
            Err(error) => return eval_error(error),
        };
        return write_all(
            table,
            handle,
            (RecordWrite::Delete, run_trigger),
            None,
            stack,
            ctx,
        );
    }

    let operate = |ctx: &mut DispatchCtx| {
        let key = match ensure_store(ctx, table) {
            Ok(k) => k,
            Err(e) => return crate::interpreter::unsupported_error(e),
        };

        // Resolve the field-name argument for field-reference methods.
        let field_no = if field_methods {
            let fname = nodes
                .first()
                .map(|n| node_text(*n, source))
                .unwrap_or_default();
            if fname.is_empty() {
                return eval_error(format!("{method}: missing field name argument"));
            }
            let store = ctx.records.get_mut(&key).expect("store just ensured");
            match store.resolve_field(&fname) {
                Ok(field_no) => Some(field_no),
                Err(error) => return eval_error(format!("{method}: {error}")),
            }
        } else {
            None
        };

        if lower == "transferfields" {
            let (from, init_key) = match values.as_slice() {
                [Value::Record(from)] => (from, true),
                [Value::Record(from), Value::Boolean(init)] => (from, *init),
                _ => {
                    return crate::interpreter::unsupported_error(format!(
                        "{method} with these arguments"
                    ))
                }
            };
            if !from.table_name.eq_ignore_ascii_case(&table.name) {
                return crate::interpreter::unsupported_error(format!("{method} across tables"));
            }
            if from.handle == Some(handle) {
                return Eval::Normal(Value::Empty);
            }
            // Resolve the source buffer like Copy, without sharing its rows or view.
            let origin = TableRef {
                name: table.name.clone(),
                temp_owner: from
                    .handle
                    .filter(|_| from.temporary)
                    .map(|h| super::store::temporary_owner(ctx, h)),
            };
            let mut view = ctx
                .records
                .get_mut(&key)
                .expect("store just ensured")
                .take_view(handle);
            let empty = RecordView::default();
            let source_view = from
                .handle
                .and_then(|h| ctx.records.get(&origin.key())?.views.get(&h))
                .unwrap_or(&empty);
            let preserve: &[FieldNo] = if init_key {
                &[]
            } else {
                ctx.records[&key].record.primary_key_fields()
            };
            view.transfer_fields_from(source_view, preserve);
            ctx.records
                .get_mut(&key)
                .expect("store just ensured")
                .put_view(handle, view);
            return Eval::Normal(Value::Empty);
        }
        let store = ctx.records.get_mut(&key).expect("store just ensured");
        let mut view = store.take_view(handle);
        let result = run_record_method(
            store,
            &mut view,
            &lower,
            method,
            field_no,
            values,
            stmt_position,
        );
        let store = ctx.records.get_mut(&key).expect("store just ensured");
        store.put_view(handle, view);
        result
    };
    match write {
        Some(write) => {
            let result =
                write_with_table_code(table, handle, (write, run_trigger), stack, ctx, operate);
            if let Eval::Error(error) = &result {
                if stmt_position
                    && matches!(write, RecordWrite::Insert)
                    && !run_trigger
                    && table.temp_owner.is_none()
                    && error.code.as_deref() == Some("DB:RecordExists")
                    && !write.observed(table, ctx)
                {
                    ctx.deferred_inserts.push((table.key(), error.clone()));
                    return Eval::Normal(Value::Empty);
                }
            }
            result
        }
        // Reset also clears the AL variables the table declares.
        None if lower == "reset" => {
            let result = operate(ctx);
            if !result.is_error() {
                crate::interpreter::dispatch::table_code::reset_record_globals(
                    &table.name,
                    handle,
                    stack,
                    ctx,
                );
            }
            result
        }
        None => operate(ctx),
    }
}

// The server fixture rec.copy covers the buffer and filters. ShareTable
// changes which rows the view addresses, never the identity of the view.
fn copy_record(
    table: &TableRef,
    handle: u64,
    values: &[Value],
    nodes: &[Node<'_>],
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    use super::store::{record_binding, temporary_owner};
    use crate::interpreter::unsupported_error;

    let (from, share) = match values {
        [Value::Record(from)] => (from, false),
        [Value::Record(from), Value::Boolean(share)] => (from, *share),
        _ => return unsupported_error("Copy with these arguments"),
    };
    if !from.table_name.eq_ignore_ascii_case(&table.name) {
        return unsupported_error("Copy across tables");
    }
    if share && (!from.temporary || table.temp_owner.is_none()) {
        return eval_error("Copy with ShareTable requires two temporary records");
    }

    // A never-used source needs an identity before the first shared write.
    let mut from_handle = from.handle;
    if share && from_handle.is_none() {
        let Some((_, h)) = record_binding(&node_text(nodes[0], source), stack, ctx) else {
            return unsupported_error("Copy cannot bind this temporary source");
        };
        from_handle = Some(h);
    }
    let origin = TableRef {
        name: table.name.clone(),
        temp_owner: from_handle
            .filter(|_| from.temporary)
            .map(|h| temporary_owner(ctx, h)),
    };
    let target = if share { &origin } else { table };
    let key = match ensure_store(ctx, target) {
        Ok(key) => key,
        Err(e) => return unsupported_error(e),
    };
    let mut view = from_handle
        .and_then(|h| ctx.records.get(&origin.key())?.views.get(&h).cloned())
        .unwrap_or_else(|| ctx.records[&key].record.new_view());
    if &origin != target {
        // Cached iteration keys and FlowField results belong to the source rows.
        view.clear_cursor();
        view.clear_flow_filter_values();
    }
    if table != target {
        if let Some(old) = ctx.records.get_mut(&table.key()) {
            old.views.remove(&handle);
        }
        ctx.temporary_owners.insert(
            handle,
            target.temp_owner.expect("temporary source bound above"),
        );
    }
    ctx.records
        .get_mut(&key)
        .expect("store just ensured")
        .put_view(handle, view);
    Eval::Normal(Value::Empty)
}

/// `TableCaption()`, `TableName()`, `FieldCaption(Field)`, `FieldNo(Field)`
/// and `FieldError(Field[, Text])`. The field argument names a field and is
/// not evaluated.
fn dispatch_names(
    table: &TableRef,
    handle: u64,
    method: &str,
    nodes: &[Node<'_>],
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let text = match (method, nodes) {
        ("fielderror", [_, text]) => match eval_expr(*text, source, stack, ctx) {
            Eval::Normal(Value::Text(text) | Value::Code(text)) => Some(text),
            Eval::Normal(other) => {
                return eval_error(format!(
                    "FieldError expects Text as its second argument, got {}",
                    other.type_name()
                ))
            }
            other => return other,
        },
        _ => None,
    };
    let key = match ensure_store(ctx, table) {
        Ok(key) => key,
        Err(error) => return crate::interpreter::unsupported_error(error),
    };
    let store = ctx.records.get(&key).expect("store just ensured");
    let field = match (method, nodes) {
        ("tablecaption" | "tablename", []) => None,
        ("fieldcaption" | "fieldno", [field]) | ("fielderror", [field] | [field, _]) => {
            match store.resolve_field(&node_text(*field, source)) {
                Ok(field) => Some(field),
                Err(error) => return eval_error(format!("{method}: {error}")),
            }
        }
        _ => return eval_error(format!("{method}: wrong number of arguments")),
    };
    match (method, field) {
        ("tablecaption", _) => Eval::Normal(Value::Text(store.captions.table().to_string())),
        ("tablename", _) => Eval::Normal(Value::Text(store.record.table_name.clone())),
        ("fieldcaption", Some(field)) => Eval::Normal(Value::Text(store.captions.field(field))),
        ("fieldno", Some(field)) => Eval::Normal(Value::Integer(i64::from(field))),
        (_, Some(field)) => {
            let fresh_view;
            let view = match store.views.get(&handle) {
                Some(view) => view,
                None => {
                    fresh_view = store.record.new_view();
                    &fresh_view
                }
            };
            messages::field_error(store, view, field, text.as_deref(), ctx)
        }
        _ => unreachable!("every name method without a field returned above"),
    }
}

/// A record write that raises table events and can run a table trigger.
#[derive(Debug, Clone, Copy)]
pub(super) enum RecordWrite {
    Insert,
    Modify,
    Delete,
}

impl RecordWrite {
    /// The operation in the event names: `Insert` of `OnBeforeInsertEvent`.
    fn event(self) -> &'static str {
        match self {
            RecordWrite::Insert => "Insert",
            RecordWrite::Modify => "Modify",
            RecordWrite::Delete => "Delete",
        }
    }

    fn trigger(self) -> &'static str {
        match self {
            RecordWrite::Insert => "OnInsert",
            RecordWrite::Modify => "OnModify",
            RecordWrite::Delete => "OnDelete",
        }
    }

    /// `xRec` is the row as the table holds it for a Modify or Delete, and
    /// the buffer itself for an Insert.
    fn x_rec_is_stored(self) -> bool {
        !matches!(self, RecordWrite::Insert)
    }

    /// Whether the table has a subscriber to OnBefore…Event or OnAfter…Event.
    fn observed(self, table: &TableRef, ctx: &mut DispatchCtx) -> bool {
        ["OnBefore", "OnAfter"].iter().any(|when| {
            crate::interpreter::dispatch::events::has_subscribers(
                "table",
                &table.name,
                &format!("{when}{}Event", self.event()),
                "",
                ctx,
            )
        })
    }
}

/// Run `operate`, the `write` of the record on view `handle`, as Business
/// Central does: OnBefore…Event, the table's trigger when `run_trigger` is
/// set and the table declares one, the write, then OnAfter…Event when the
/// write succeeded. Subscribers get the events whatever RunTrigger says.
fn write_with_table_code(
    table: &TableRef,
    handle: u64,
    (write, run_trigger): (RecordWrite, bool),
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
    operate: impl FnOnce(&mut DispatchCtx) -> Eval,
) -> Eval {
    use crate::interpreter::dispatch::table_code::{declares, run_table_code, TableCode};

    let stored = write.x_rec_is_stored();
    // Made only when a subscriber or trigger will see it: copying a
    // temporary record copies its rows. Taken before the write even when
    // only the OnAfter event has subscribers: afterwards the stored row
    // already holds the new values.
    let mut x_rec: Option<Value> = None;
    if write.observed(table, ctx) {
        x_rec = Some(x_rec_of(table, handle, stored, ctx));
    }
    if let Err(error) = raise_table_event(
        table,
        handle,
        (&mut x_rec, stored),
        &format!("OnBefore{}Event", write.event()),
        run_trigger,
        stack,
        ctx,
    ) {
        return error;
    }
    let trigger = TableCode::Trigger(write.trigger());
    if run_trigger && declares(ctx, &table.name, trigger) {
        let x_rec = x_rec
            .get_or_insert_with(|| x_rec_of(table, handle, stored, ctx))
            .clone();
        if let Some(result) = run_table_code(
            record_value_on(table, handle),
            x_rec,
            trigger,
            Vec::new(),
            stack,
            ctx,
        ) {
            if matches!(result, Eval::Error(_)) {
                return result;
            }
        }
    }
    let result = operate(ctx);
    let succeeded = matches!(result, Eval::Normal(ref value) if *value != Value::Boolean(false));
    if succeeded {
        if let Err(error) = raise_table_event(
            table,
            handle,
            (&mut x_rec, stored),
            &format!("OnAfter{}Event", write.event()),
            run_trigger,
            stack,
            ctx,
        ) {
            return error;
        }
    }
    result
}

/// `DeleteAll([RunTrigger])`, or `ModifyAll(Field, Value[, RunTrigger])`
/// with `assign` holding the field and its value.
///
/// Business Central writes the rows one at a time when the table has
/// subscribers to the Delete or Modify events, or trigger code
/// ("AL database methods and performance on SQL Server", ModifyAll and
/// DeleteAll), and each row then goes through the events and, with
/// RunTrigger, the trigger, as Delete and Modify do. The rows are written
/// here one at a time on the caller's view when a subscriber or a trigger
/// that RunTrigger runs would see them, and in one pass otherwise. The
/// caller's buffer and filters are as they were afterwards.
pub(super) fn write_all(
    table: &TableRef,
    handle: u64,
    (write, run_trigger): (RecordWrite, bool),
    assign: Option<(FieldNo, Value)>,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    use crate::interpreter::dispatch::table_code::{declares, without_record_globals, TableCode};

    let method = match write {
        RecordWrite::Modify => "ModifyAll",
        _ => "DeleteAll",
    };
    let row_by_row = write.observed(table, ctx)
        || (run_trigger && declares(ctx, &table.name, TableCode::Trigger(write.trigger())));
    let key = match ensure_store(ctx, table) {
        Ok(key) => key,
        Err(error) => return crate::interpreter::unsupported_error(error),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let mut view = store.take_view(handle);
    if !row_by_row {
        let result = match assign {
            Some((field, value)) => store
                .record
                .modify_all_in(&view, field, value, false)
                .map(drop),
            None => store.record.delete_all_in(&mut view, false).map(drop),
        };
        store.put_view(handle, view);
        return match result {
            Ok(()) => Eval::Normal(Value::Empty),
            Err(error) => eval_error(format!("{method}: {error}")),
        };
    }
    if let Some((field, _)) = &assign {
        if store.record.primary_key_fields().contains(field) {
            store.put_view(handle, view);
            return eval_error(format!(
                "{method}: {}",
                crate::mock::record::RecordError::PrimaryKeyModifyAll(*field)
            ));
        }
    }
    let rows = store.record.matching_keys_in(&view);
    let saved = view.clone();
    store.put_view(handle, view);
    let restore = |ctx: &mut DispatchCtx| {
        let mut saved = saved.clone();
        if matches!(write, RecordWrite::Delete) {
            saved.clear_cursor();
        }
        if let Some(store) = ctx.records.get_mut(&key) {
            store.put_view(handle, saved);
        }
    };
    let each_row = |ctx: &mut DispatchCtx| {
        for row in rows {
            let store = ctx.records.get_mut(&key).expect("store just ensured");
            let mut view = store.take_view(handle);
            // Code that ran for an earlier row can have removed this one.
            let loaded = store.record.get_in(&mut view, row).is_ok();
            if loaded {
                if let Some((field, value)) = &assign {
                    store.record.field_set_in(&mut view, *field, value.clone());
                }
            }
            store.put_view(handle, view);
            if !loaded {
                continue;
            }
            let result =
                write_with_table_code(table, handle, (write, run_trigger), stack, ctx, |ctx| {
                    let store = ctx.records.get_mut(&key).expect("store just ensured");
                    let mut view = store.take_view(handle);
                    let result = match write {
                        RecordWrite::Modify => store.record.modify_in(&mut view, false),
                        _ => store.record.delete_in(&mut view, false),
                    };
                    store.put_view(handle, view);
                    match result {
                        Ok(()) => Eval::Normal(Value::Boolean(true)),
                        Err(error) => eval_error(format!("{method}: {error}")),
                    }
                });
            if result.is_error() {
                return result;
            }
        }
        Eval::Normal(Value::Empty)
    };
    // The rows' table code runs on a copy of the record whose globals start
    // at their defaults: "When you use DeleteAll(true), a copy of the AL
    // variable with its initial values is created" (Insert, Modify,
    // ModifyAll, Delete, DeleteAll, and Truncate methods on Learn).
    let result = without_record_globals(handle, ctx, each_row);
    restore(ctx);
    result
}

/// `Rec.Rename(key values…)`, the new primary key with all its parts.
///
/// The new key goes into the buffer first, so OnBeforeRenameEvent, OnRename
/// and OnAfterRenameEvent get it as `Rec` and the row as stored as `xRec`.
/// The row then moves to the new key with the buffer written to it, so what
/// OnRename sets on `Rec` is saved, and every field that relates to the old
/// key gets the new one (see [`RelationIndex`]). A failure leaves the buffer
/// as it was.
fn dispatch_rename(
    table: &TableRef,
    handle: u64,
    values: Vec<Value>,
    stmt_position: bool,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    use crate::interpreter::dispatch::{events, table_code};

    let key = match ensure_store(ctx, table) {
        Ok(key) => key,
        Err(error) => return crate::interpreter::unsupported_error(error),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    if values.len() != store.record.primary_key_len() {
        return eval_error(format!(
            "Rename: requires all {} primary-key values (got {})",
            store.record.primary_key_len(),
            values.len()
        ));
    }
    let pk_fields: Vec<FieldNo> = store.record.primary_key_fields().to_vec();
    let mut new_key = Vec::with_capacity(values.len());
    for (field, value) in pk_fields.iter().copied().zip(values) {
        match store.coerce_to_field(field, value) {
            Ok(coerced) => new_key.push((field, coerced)),
            Err(error) => return eval_error(format!("Rename: {error}")),
        }
    }
    let view = store.take_view(handle);
    let old_key: Vec<(FieldNo, Value)> = pk_fields
        .iter()
        .map(|&field| {
            let value = store
                .record
                .field_get_in(&view, field)
                .or_else(|| store.field_defaults.get(&field))
                .cloned()
                .unwrap_or(Value::Empty);
            (field, value)
        })
        .collect();
    store.put_view(handle, view);
    // A temporary record has no related rows in the database.
    let cascades = match table.temp_owner {
        Some(_) => Vec::new(),
        None => match relation_index(ctx).rename_cascades(&*Arc::clone(&ctx.source), &table.name) {
            Ok(cascades) => cascades,
            Err(reason) => return eval_error(format!("Rename: {reason}")),
        },
    };
    // A Rename to a key the table holds raises even where its value is used
    // (server rows rec.rename.existing.if and rec.rename.existing.used).
    let failed = |store: &RecordStore, error: crate::mock::record::RecordError| match error {
        crate::mock::record::RecordError::DuplicateKey => messages::record_exists(store, &new_key),
        crate::mock::record::RecordError::NotFound if stmt_position => {
            messages::record_not_found(store, &old_key)
        }
        error if stmt_position => eval_error(format!("Rename: {error}")),
        _ => Eval::Normal(Value::Boolean(false)),
    };

    let trigger = table_code::TableCode::Trigger("OnRename");
    let has_trigger = table_code::declares(ctx, &table.name, trigger);
    let observed = has_trigger
        || ["OnBeforeRenameEvent", "OnAfterRenameEvent"]
            .iter()
            .any(|event| events::has_subscribers("table", &table.name, event, "", ctx));
    // The row as stored, read while the buffer still holds the old key.
    let mut x_rec = observed.then(|| x_rec_of(table, handle, true, ctx));

    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let mut view = store.take_view(handle);
    let started = store.record.start_rename_in(&mut view, new_key.clone());
    store.put_view(handle, view);
    let pending = match started {
        Ok(pending) => pending,
        Err(error) => return failed(store, error),
    };

    let mut code_result = raise_table_event(
        table,
        handle,
        (&mut x_rec, true),
        "OnBeforeRenameEvent",
        true,
        stack,
        ctx,
    );
    // `observed` covers the trigger, so `x_rec` holds the stored row here.
    if let (Ok(()), true, Some(x_rec)) = (&code_result, has_trigger, x_rec.clone()) {
        if let Some(result @ Eval::Error(_)) = table_code::run_table_code(
            record_value_on(table, handle),
            x_rec,
            trigger,
            Vec::new(),
            stack,
            ctx,
        ) {
            code_result = Err(result);
        }
    }

    let key = match ensure_store(ctx, table) {
        Ok(key) => key,
        Err(error) => return crate::interpreter::unsupported_error(error),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let mut view = store.take_view(handle);
    let finished = match code_result {
        Ok(()) => store.record.finish_rename_in(&mut view, pending),
        Err(error) => {
            store.record.cancel_rename_in(&mut view, pending);
            store.put_view(handle, view);
            return error;
        }
    };
    store.put_view(handle, view);
    if let Err(error) = finished {
        return failed(store, error);
    }
    if let Err(error) = cascade_rename(&key, &cascades, &old_key, &new_key, ctx) {
        return eval_error(format!("Rename: {error}"));
    }
    if let Err(error) = raise_table_event(
        table,
        handle,
        (&mut x_rec, true),
        "OnAfterRenameEvent",
        true,
        stack,
        ctx,
    ) {
        return error;
    }
    Eval::Normal(Value::Boolean(true))
}

/// The workspace's table relations, built on first use.
fn relation_index(ctx: &mut DispatchCtx) -> Arc<RelationIndex> {
    match &ctx.relations {
        Some(index) => Arc::clone(index),
        None => {
            let index = Arc::new(RelationIndex::build(&*ctx.source));
            ctx.relations = Some(Arc::clone(&index));
            index
        }
    }
}

/// Give every field in `cascades` the new value of the renamed key where it
/// holds the old one. `renamed` is the store key of the renamed table. A
/// related table no code has touched holds no rows and is skipped.
fn cascade_rename(
    renamed: &str,
    cascades: &[RenameCascade],
    old_key: &[(FieldNo, Value)],
    new_key: &[(FieldNo, Value)],
    ctx: &mut DispatchCtx,
) -> Result<(), String> {
    for cascade in cascades {
        let key_field = ctx
            .records
            .get(renamed)
            .expect("the renamed table has a store")
            .resolve_field(&cascade.key_field)?;
        let value_of = |key: &[(FieldNo, Value)]| {
            key.iter()
                .find(|(field, _)| *field == key_field)
                .map(|(_, value)| value.clone())
        };
        let (Some(old), Some(new)) = (value_of(old_key), value_of(new_key)) else {
            continue;
        };
        if old == new {
            continue;
        }
        let related = TableRef::persistent(cascade.table.clone()).key();
        let Some(store) = ctx.records.get_mut(&related) else {
            continue;
        };
        let field = store.resolve_field(&cascade.field)?;
        let old = store.coerce_to_field(field, old)?;
        let new = store.coerce_to_field(field, new)?;
        store
            .record
            .replace_field_value(field, &old, new)
            .map_err(|error| {
                format!(
                    "updating field {} of table {}: {error}",
                    cascade.field, cascade.table
                )
            })?;
    }
    Ok(())
}

/// Raise table event `event` (`OnAfterInsertEvent`, ...) on the record on
/// view `handle`: subscribers get it as `Rec` (sharing the view, so their
/// changes are the caller's), with `xRec` and `RunTrigger`.
fn raise_table_event(
    table: &TableRef,
    handle: u64,
    (x_rec, stored): (&mut Option<Value>, bool),
    event: &str,
    run_trigger: bool,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<(), Eval> {
    if !crate::interpreter::dispatch::events::has_subscribers("table", &table.name, event, "", ctx)
    {
        return Ok(());
    }
    let x_rec = x_rec
        .get_or_insert_with(|| x_rec_of(table, handle, stored, ctx))
        .clone();
    let mut values = vec![
        record_value_on(table, handle),
        x_rec,
        Value::Boolean(run_trigger),
    ];
    crate::interpreter::dispatch::events::raise(
        "table",
        &table.name,
        event,
        "",
        &["Rec", "xRec", "RunTrigger"],
        &mut values,
        None,
        stack,
        ctx,
    )
}

/// Insert on a temporary record. Business Central 29 sets each FlowField to zero
/// in the buffer and in the stored row (checked on 2026-11-28). A failed insert
/// leaves the buffer as it was.
fn insert_temporary(
    store: &mut RecordStore,
    view: &mut RecordView,
    run_trigger: bool,
) -> Result<(), crate::mock::record::RecordError> {
    let saved: Vec<(FieldNo, Option<Value>)> = store
        .flowfields
        .keys()
        .map(|&field| (field, store.record.field_get_in(view, field).cloned()))
        .collect();
    for &(field, _) in &saved {
        let zero = store
            .field_defaults
            .get(&field)
            .cloned()
            .unwrap_or(Value::Empty);
        store.record.field_set_in(view, field, zero);
    }
    let result = store.record.insert_in(view, run_trigger);
    if result.is_err() {
        for (field, value) in saved {
            store
                .record
                .field_set_in(view, field, value.unwrap_or(Value::Empty));
        }
    }
    result
}

/// The record-method body proper, operating on a taken-out view so early
/// returns cannot lose the view (the caller reinserts it unconditionally).
fn run_record_method(
    store: &mut RecordStore,
    view: &mut RecordView,
    lower: &str,
    method: &str,
    field_no: Option<FieldNo>,
    values: Vec<Value>,
    stmt_position: bool,
) -> Eval {
    use crate::mock::record::RecordError;

    // Map a mutation failure with BC statement/expression semantics:
    // a statement-position failure raises; `if Rec.Insert() then` takes the
    // false branch. Capability errors (trigger execution) always raise.
    let mutation_result = |method: &str,
                           store: &RecordStore,
                           view: &RecordView,
                           result: Result<(), RecordError>| match result {
        Ok(()) => Eval::Normal(Value::Boolean(true)),
        Err(error @ RecordError::TriggerExecutionUnsupported(_)) => {
            crate::interpreter::unsupported_error(format!("{method}: {error}"))
        }
        Err(RecordError::DuplicateKey) if stmt_position => {
            messages::record_exists(store, &messages::buffer_key(store, view))
        }
        Err(RecordError::NotFound) if stmt_position => {
            messages::record_not_found(store, &messages::buffer_key(store, view))
        }
        Err(error) if stmt_position => eval_error(format!("{method}: {error}")),
        Err(_) => Eval::Normal(Value::Boolean(false)),
    };
    // A find-class miss errors in statement position and yields false in
    // expression position. `Find('=')` looks for the buffer's key, the other
    // forms for any row within the filters.
    let find_result = |method: &str,
                       store: &RecordStore,
                       view: &RecordView,
                       found: Result<bool, RecordError>| match found {
        Ok(true) => Eval::Normal(Value::Boolean(true)),
        Ok(false) if stmt_position && method == "Find=" => {
            messages::record_not_found(store, &messages::buffer_key(store, view))
        }
        Ok(false) if stmt_position => messages::nothing_found(store, view),
        Ok(false) => Eval::Normal(Value::Boolean(false)),
        Err(error) => eval_error(format!("{}: {error}", method.trim_end_matches('='))),
    };

    match lower {
        "init" => {
            if let Err(error) = require_no_args("Init", &values) {
                return eval_error(error);
            }
            store.record.init_in(view);
            Eval::Normal(Value::Empty)
        }
        "reset" => {
            if let Err(error) = require_no_args("Reset", &values) {
                return eval_error(error);
            }
            store.record.reset_in(view);
            Eval::Normal(Value::Empty)
        }
        "ascending" => match values.as_slice() {
            [] => Eval::Normal(Value::Boolean(store.record.is_ascending_in(view))),
            [Value::Boolean(ascending)] => {
                store.record.set_ascending_in(view, *ascending);
                Eval::Normal(Value::Boolean(*ascending))
            }
            _ => eval_error("Ascending expects an optional Boolean"),
        },
        "insert" => match optional_boolean("Insert", &values) {
            Ok(run_trigger) if store.temporary => {
                let result = insert_temporary(store, view, run_trigger);
                mutation_result("Insert", store, view, result)
            }
            Ok(run_trigger) => {
                let result = store.record.insert_in(view, run_trigger);
                mutation_result("Insert", store, view, result)
            }
            Err(error) => eval_error(error),
        },
        "modify" => match optional_boolean("Modify", &values) {
            Ok(run_trigger) => {
                let result = store.record.modify_in(view, run_trigger);
                mutation_result("Modify", store, view, result)
            }
            Err(error) => eval_error(error),
        },
        "delete" => match optional_boolean("Delete", &values) {
            Ok(run_trigger) => {
                let result = store.record.delete_in(view, run_trigger);
                mutation_result("Delete", store, view, result)
            }
            Err(error) => eval_error(error),
        },
        "get" => {
            let key_len = store.record.primary_key_len();
            if values.len() > key_len {
                return eval_error(format!(
                    "Get: {} values given for a primary key of {} fields",
                    values.len(),
                    key_len
                ));
            }
            // Coerce each given key part to the declared PK field type so a Text
            // literal matches a Code key and an Integer a Decimal one.
            let pk_fields: Vec<FieldNo> = store.record.primary_key_fields().to_vec();
            let mut key_values = Vec::with_capacity(key_len);
            for (field, value) in pk_fields.into_iter().zip(values) {
                match store.coerce_to_field(field, value) {
                    Ok(coerced) => key_values.push(coerced),
                    Err(error) => return eval_error(format!("Get: {error}")),
                }
            }
            // Key fields left out take their declared default, as BC fills them.
            let key_values = match store.record.key_with_defaults(key_values) {
                Ok(key) => key,
                Err(field) => {
                    return eval_error(format!(
                        "Get: primary-key field {field} of table '{}' has no declared \
                         default, so Get needs every key value",
                        store.record.table_name
                    ));
                }
            };
            let fields = store.record.primary_key_fields().to_vec();
            match store.record.get_in(view, key_values.clone()) {
                Ok(()) => Eval::Normal(Value::Boolean(true)),
                Err(_) if stmt_position => messages::record_not_found(
                    store,
                    &fields.into_iter().zip(key_values).collect::<Vec<_>>(),
                ),
                Err(_) => Eval::Normal(Value::Boolean(false)),
            }
        }
        "mark" | "markedonly" => {
            let set = match values.as_slice() {
                [] => None,
                [Value::Boolean(flag)] => Some(*flag),
                _ => return eval_error(format!("{method} expects an optional Boolean")),
            };
            let active = if lower == "mark" {
                store.record.mark_in(view, set)
            } else {
                store.record.marked_only_in(view, set)
            };
            Eval::Normal(Value::Boolean(active))
        }
        "getfilter" | "getfilters" => {
            if let Err(error) = require_no_args(method, &values) {
                return eval_error(error);
            }
            let text = match field_no {
                Some(field) => store
                    .record
                    .filter_sources_in(view)
                    .into_iter()
                    .find(|(number, _)| *number == field)
                    .map(|(_, source)| messages::filter_text(&source))
                    .unwrap_or_default(),
                None => messages::filters_text(store, view),
            };
            Eval::Normal(Value::Text(text))
        }
        "setrange" => {
            let f = field_no.unwrap();
            let mut values = values;
            if matches!(store.field_defaults.get(&f), Some(Value::Code(_))) {
                for value in &mut values {
                    if let Value::Text(s) | Value::Code(s) = value {
                        *value = Value::Code(s.trim().to_uppercase());
                    }
                }
            }
            match values.len() {
                0 => {
                    store.record.clear_filter_in(view, f);
                    Eval::Normal(Value::Empty)
                }
                1 => {
                    store
                        .record
                        .set_range_in(view, f, values[0].clone(), values[0].clone());
                    Eval::Normal(Value::Empty)
                }
                2 => {
                    store
                        .record
                        .set_range_in(view, f, values[0].clone(), values[1].clone());
                    Eval::Normal(Value::Empty)
                }
                count => eval_error(format!(
                    "SetRange: expected at most two values after the field, got {count}"
                )),
            }
        }
        "setfilter" => {
            let f = field_no.unwrap();
            let raw = match values.first() {
                Some(Value::Text(s)) | Some(Value::Code(s)) => s.clone(),
                Some(value) => {
                    return eval_error(format!(
                        "SetFilter: filter expression must be Text or Code, got {}",
                        value.type_name()
                    ))
                }
                None => return eval_error("SetFilter: missing filter expression"),
            };
            // Single left-to-right pass (shared with StrSubstNo): substituted
            // text is never re-scanned, so a value containing `%1` stays
            // literal and `%10` cannot be corrupted by the `%1` replacement.
            // A placeholder type the filter cannot render is a local gap,
            // while a filter grown past the text limit is a plain error.
            let mut gap = None;
            let expr = match crate::interpreter::dispatch::substitute_placeholders_with(
                &raw,
                values.len() - 1,
                |n| render_filter_value(&values[n]).inspect_err(|error| gap = Some(error.clone())),
            ) {
                Ok(expr) => expr,
                Err(error) if gap.is_some() => {
                    return crate::interpreter::unsupported_error(format!("SetFilter: {error}"))
                }
                Err(error) => return eval_error(format!("SetFilter: {error}")),
            };
            if expr.is_empty() {
                store.record.clear_filter_in(view, f);
                return Eval::Normal(Value::Empty);
            }
            let field = store.field_defaults.get(&f);
            match crate::mock::filter::parse_for_field(&expr, field) {
                Ok((predicate, display)) => {
                    store
                        .record
                        .set_parsed_filter_in(view, f, predicate, display);
                    Eval::Normal(Value::Empty)
                }
                Err(crate::mock::filter::FilterParseError::InvalidValue(value)) => {
                    let detail = if value.starts_with('%') {
                        format!("The variable \"{value}\" was not understood.")
                    } else {
                        format!(
                            "The value \"{value}\" can't be evaluated into type {}.",
                            field.unwrap().type_name()
                        )
                    };
                    crate::interpreter::coded_error(format!("The filter \"{expr}\" is not valid for the {} field on the {} table. {detail}",store.captions.field(f),store.captions.table()),"Filter:CSide")
                }
                Err(e) => crate::interpreter::unsupported_error(format!("SetFilter: {e}")),
            }
        }
        "findset" => {
            if values.len() > 2
                || values
                    .iter()
                    .any(|value| !matches!(value, Value::Boolean(_)))
            {
                return eval_error("FindSet: expects up to two optional Boolean arguments");
            }
            let found = store.record.find_first_in(view);
            find_result("FindSet", store, view, found)
        }
        "findfirst" => {
            if let Err(error) = require_no_args("FindFirst", &values) {
                return eval_error(error);
            }
            let found = store.record.find_first_in(view);
            find_result("FindFirst", store, view, found)
        }
        "findlast" => {
            if let Err(error) = require_no_args("FindLast", &values) {
                return eval_error(error);
            }
            let found = store.record.find_last_in(view);
            find_result("FindLast", store, view, found)
        }
        "find" => {
            let which = match values.as_slice() {
                [] => "=",
                [Value::Text(which)] | [Value::Code(which)] => which.as_str(),
                _ => return eval_error("Find: expects at most one Text or Code argument"),
            };
            let found = store.record.find_in(view, which);
            let method = if which == "=" { "Find=" } else { "Find" };
            find_result(method, store, view, found)
        }
        "next" => {
            let steps = match values.as_slice() {
                [] => 1,
                [Value::Integer(steps)] => match i32::try_from(*steps) {
                    Ok(steps) => steps,
                    Err(_) => {
                        return eval_error(format!(
                            "Next: step count {steps} is outside Integer range"
                        ))
                    }
                },
                _ => return eval_error("Next: expects one optional Integer step count"),
            };
            match store.record.next_in(view, steps) {
                Ok(moved) => Eval::Normal(Value::Integer(moved as i64)),
                Err(e) => eval_error(format!("Next: {e}")),
            }
        }
        "count" | "countapprox" => {
            if let Err(error) = require_no_args(method, &values) {
                return eval_error(error);
            }
            Eval::Normal(Value::Integer(store.record.count_in(view) as i64))
        }
        "isempty" => {
            if let Err(error) = require_no_args("IsEmpty", &values) {
                return eval_error(error);
            }
            Eval::Normal(Value::Boolean(store.record.is_empty_in(view)))
        }
        other => crate::interpreter::unsupported_error(format!("the record method {other}")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
    use crate::interpreter::scope::Eval;
    use crate::interpreter::value::Value;
    use crate::test_support::MockSource as Workspace;

    /// Key ("Item No.", "Line No."). `Line No.` is an Integer, so a `Get`
    /// that gives only "Item No." looks for `Line No.` = 0.
    const PRICE_LINE_TABLE: &str = r#"table 50110 "Price Line"
{
    fields
    {
        field(1; "Item No."; Code[20]) { }
        field(2; "Line No."; Integer) { }
    }
    keys
    {
        key(PK; "Item No.", "Line No.") { Clustered = true; }
    }
}
"#;

    const PRICE_LINE_TESTS: &str = r#"codeunit 50111 "Price Line Tests"
{
    procedure InsertFiveThenGetPartial(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        PriceLine.Init();
        PriceLine."Item No." := 'A';
        PriceLine."Line No." := 5;
        PriceLine.Insert();
        exit(PriceLine.Get('A'));
    end;

    procedure InsertFiveThenGetExact(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        PriceLine.Init();
        PriceLine."Item No." := 'A';
        PriceLine."Line No." := 5;
        PriceLine.Insert();
        exit(PriceLine.Get('A', 5));
    end;

    procedure InsertZeroThenGetPartial(): Integer
    var
        PriceLine: Record "Price Line";
        Found: Boolean;
    begin
        PriceLine.Init();
        PriceLine."Item No." := 'A';
        PriceLine."Line No." := 0;
        PriceLine.Insert();
        PriceLine.Init();
        PriceLine."Item No." := 'A';
        PriceLine."Line No." := 9;
        Found := PriceLine.Get('A');
        if not Found then
            exit(-1);
        exit(PriceLine."Line No.");
    end;

    procedure GetTooManyValues(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        exit(PriceLine.Get('A', 5, 1));
    end;
}
"#;

    const INIT_TABLE: &str = r#"table 50100 T
{
    fields
    {
        field(1; No; Code[20]) { }
        field(2; Quantity; Integer) { InitValue = 7; }
    }
    keys
    {
        key(PK; No) { }
    }
}
"#;

    const INIT_TESTS: &str = r#"codeunit 50102 "Init Tests"
{
    procedure InitRestoresInitValue(): Integer
    var
        R: Record T;
    begin
        R.Quantity := 3;
        R.Init();
        exit(R.Quantity);
    end;
}
"#;

    const SETUP_TESTS: &str = r#"codeunit 50112 "Setup Tests"
{
    procedure GetBlankKeyAfterInsert(): Integer
    var
        R: Record T;
        R2: Record T;
    begin
        R.Init();
        R.Quantity := 3;
        R.Insert();
        if not R2.Get() then
            exit(-1);
        exit(R2.Quantity);
    end;

    procedure GetOnEmptyTable(): Boolean
    var
        R: Record T;
    begin
        exit(R.Get());
    end;

    procedure GetStatementOnEmptyTable()
    var
        R: Record T;
    begin
        R.Get();
    end;
}
"#;

    const FIND_TESTS: &str = r#"codeunit 50113 "Find Tests"
{
    local procedure Setup(var PriceLine: Record "Price Line")
    begin
        PriceLine.Init();
        PriceLine."Item No." := 'A';
        PriceLine."Line No." := 1;
        PriceLine.Insert();
        PriceLine."Line No." := 2;
        PriceLine.Insert();
    end;

    procedure FindWithoutArgument(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine."Line No." := 2;
        exit(PriceLine.Find());
    end;

    procedure FindEqualMisses(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine."Line No." := 3;
        exit(PriceLine.Find('='));
    end;

    procedure FindEqualOutsideFilter(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine.SetRange("Line No.", 1);
        PriceLine."Line No." := 2;
        exit(PriceLine.Find('='));
    end;

    procedure FindEqualThenNext(): Integer
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine."Line No." := 1;
        PriceLine.Find('=');
        if PriceLine.Next() <> 1 then
            exit(-1);
        exit(PriceLine."Line No.");
    end;

    procedure FindNextLarger(): Integer
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine."Line No." := 5;
        if not PriceLine.Find('=><') then
            exit(-1);
        exit(PriceLine."Line No.");
    end;

    procedure FindMissInStatement()
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        PriceLine."Line No." := 3;
        PriceLine.Find();
    end;

    procedure FindEmptyString(): Boolean
    var
        PriceLine: Record "Price Line";
    begin
        Setup(PriceLine);
        exit(PriceLine.Find(''));
    end;
}
"#;

    const FORM_TABLE: &str = r#"table 50103 Forms
{
    fields
    {
        field(1; No; Code[20]) { }
        field(2; Amount; Decimal) { InitValue = 1.5; }
        field(3; Active; Boolean) { InitValue = true; }
        field(4; Note; Text[30]) { InitValue = 'abc'; }
    }
    keys
    {
        key(PK; No) { }
    }
}
"#;

    const FORM_TESTS: &str = r#"codeunit 50104 "Form Tests"
{
    procedure InitValueForms(): Boolean
    var
        R: Record Forms;
    begin
        R.Init();
        exit((R.Amount = 1.5) and R.Active and (R.Note = 'abc'));
    end;
}
"#;

    fn run_sources(sources: &[(&str, &str)], object: &str, proc: &str) -> Eval {
        let ws = Arc::new(Workspace::new());
        for (path, src) in sources {
            ws.file_index
                .add_file(std::path::PathBuf::from(path), src.to_string());
        }
        let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
        dispatch_call(Some(object), proc, vec![], &mut ctx)
    }

    fn run(object: &str, proc: &str) -> Eval {
        run_sources(
            &[
                ("/ws/PriceLine.al", PRICE_LINE_TABLE),
                ("/ws/PriceLineTests.al", PRICE_LINE_TESTS),
            ],
            object,
            proc,
        )
    }

    fn ok(eval: Eval) -> Value {
        match eval {
            Eval::Normal(v) | Eval::Exit(v) => v,
            Eval::Error(e) => panic!("unexpected error: {}", e.message),
            Eval::Break | Eval::Continue => panic!("unexpected break/continue"),
        }
    }

    #[test]
    fn get_with_omitted_trailing_key_uses_default() {
        // Only ('A', 5) is stored, so Get('A') looks for ('A', 0) and misses.
        assert_eq!(
            ok(run("Price Line Tests", "InsertFiveThenGetPartial")),
            Value::Boolean(false)
        );
        // The exact key finds the row, so the miss above comes from the key.
        assert_eq!(
            ok(run("Price Line Tests", "InsertFiveThenGetExact")),
            Value::Boolean(true)
        );
        // ('A', 0) is stored, so Get('A') finds it and loads its Line No.
        assert_eq!(
            ok(run("Price Line Tests", "InsertZeroThenGetPartial")),
            Value::Integer(0)
        );
    }

    #[test]
    fn get_with_more_values_than_key_fields_is_an_error() {
        match run("Price Line Tests", "GetTooManyValues") {
            Eval::Error(error) => assert!(
                error
                    .message
                    .contains("3 values given for a primary key of 2 fields"),
                "unexpected message: {}",
                error.message
            ),
            other => panic!("expected an interpreter error, got {other:?}"),
        }
    }

    #[test]
    fn get_with_no_values_finds_the_blank_key_row() {
        let sources = [("/ws/T.al", INIT_TABLE), ("/ws/SetupTests.al", SETUP_TESTS)];
        assert_eq!(
            ok(run_sources(
                &sources,
                "Setup Tests",
                "GetBlankKeyAfterInsert"
            )),
            Value::Integer(3)
        );
        assert_eq!(
            ok(run_sources(&sources, "Setup Tests", "GetOnEmptyTable")),
            Value::Boolean(false)
        );
        match run_sources(&sources, "Setup Tests", "GetStatementOnEmptyTable") {
            Eval::Error(error) => assert_eq!(
                error.message,
                "The T does not exist. Identification fields and values: No=''"
            ),
            other => panic!("expected an interpreter error, got {other:?}"),
        }
    }

    #[test]
    fn find_without_argument_and_with_a_string_follow_business_central() {
        let sources = [
            ("/ws/PriceLine.al", PRICE_LINE_TABLE),
            ("/ws/FindTests.al", FIND_TESTS),
        ];
        let run = |proc: &str| run_sources(&sources, "Find Tests", proc);
        assert_eq!(ok(run("FindWithoutArgument")), Value::Boolean(true));
        assert_eq!(ok(run("FindEqualMisses")), Value::Boolean(false));
        assert_eq!(ok(run("FindEqualOutsideFilter")), Value::Boolean(false));
        assert_eq!(ok(run("FindEqualThenNext")), Value::Integer(2));
        assert_eq!(ok(run("FindNextLarger")), Value::Integer(2));
        for (proc, text) in [
            (
                "FindMissInStatement",
                "The Price Line does not exist. Identification fields and values: Item No.='A',Line No.='3'",
            ),
            (
                "FindEmptyString",
                "invalid character in the Find expression ''",
            ),
        ] {
            match run(proc) {
                Eval::Error(error) => assert!(
                    error.message.contains(text),
                    "{proc}: unexpected message: {}",
                    error.message
                ),
                other => panic!("{proc}: expected an interpreter error, got {other:?}"),
            }
        }
    }

    #[test]
    fn init_applies_init_value() {
        let sources = [("/ws/T.al", INIT_TABLE), ("/ws/InitTests.al", INIT_TESTS)];
        // Init writes the InitValue over the caller's Quantity.
        assert_eq!(
            ok(run_sources(&sources, "Init Tests", "InitRestoresInitValue")),
            Value::Integer(7)
        );
    }

    #[test]
    fn init_value_decimal_boolean_and_text_literals_apply() {
        let sources = [
            ("/ws/Forms.al", FORM_TABLE),
            ("/ws/FormTests.al", FORM_TESTS),
        ];
        assert_eq!(
            ok(run_sources(&sources, "Form Tests", "InitValueForms")),
            Value::Boolean(true)
        );
    }

    const FLOW_HDR_TABLE: &str = r#"table 50100 Hdr
{
    fields
    {
        field(1; No; Code[20]) { }
        field(2; OpenLines; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = Count(Line WHERE (DocNo = FIELD(No)));
        }
    }
    keys
    {
        key(PK; No) { }
    }
}
"#;

    const FLOW_LINE_TABLE: &str = r#"table 50101 Line
{
    fields
    {
        field(1; DocNo; Code[20]) { }
        field(2; LineNo; Integer) { }
    }
    keys
    {
        key(PK; DocNo, LineNo) { }
    }
}
"#;

    const FLOW_TESTS: &str = r#"codeunit 50105 "Flow Tests"
{
    procedure OpenLinesBeforeCalc(): Integer
    var
        H: Record Hdr;
        L: Record Line;
    begin
        H.No := 'D1';
        H.Insert();
        L.DocNo := 'D1';
        L.LineNo := 10;
        L.Insert();
        H.Get('D1');
        exit(H.OpenLines);
    end;

    procedure OpenLinesAfterCalc(): Integer
    var
        H: Record Hdr;
        L: Record Line;
    begin
        H.No := 'D1';
        H.Insert();
        L.DocNo := 'D1';
        L.LineNo := 10;
        L.Insert();
        H.Get('D1');
        H.CalcFields(OpenLines);
        exit(H.OpenLines);
    end;

    procedure OpenLinesAfterCalcThenGet(): Integer
    var
        H: Record Hdr;
        L: Record Line;
    begin
        H.No := 'D1';
        H.Insert();
        L.DocNo := 'D1';
        L.LineNo := 10;
        L.Insert();
        H.Get('D1');
        H.CalcFields(OpenLines);
        H.Get('D1');
        exit(H.OpenLines);
    end;

    procedure OpenLinesStoredThenGet(): Integer
    var
        H: Record Hdr;
        L: Record Line;
    begin
        H.No := 'D1';
        H.Insert();
        L.DocNo := 'D1';
        L.LineNo := 10;
        L.Insert();
        H.Get('D1');
        H.CalcFields(OpenLines);
        H.Modify();
        H.Get('D1');
        exit(H.OpenLines);
    end;

    procedure OpenLinesStoredThenFindFirst(): Integer
    var
        H: Record Hdr;
        L: Record Line;
    begin
        H.No := 'D1';
        H.Insert();
        L.DocNo := 'D1';
        L.LineNo := 10;
        L.Insert();
        H.Get('D1');
        H.CalcFields(OpenLines);
        H.Modify();
        H.FindFirst();
        exit(H.OpenLines);
    end;

    procedure TestFieldOnUncalculatedFlowField()
    var
        H: Record Hdr;
        L: Record Line;
    begin
        L.DocNo := 'X';
        L.LineNo := 10;
        L.Insert();
        H.Init();
        H.No := 'X';
        H.Insert();
        H.CalcFields(OpenLines);
        H.Modify();
        H.Get('X');
        H.TestField(OpenLines);
    end;

    procedure TestFieldWithValueOnUncalculatedFlowField()
    var
        H: Record Hdr;
        L: Record Line;
    begin
        L.DocNo := 'X';
        L.LineNo := 10;
        L.Insert();
        H.Init();
        H.No := 'X';
        H.Insert();
        H.CalcFields(OpenLines);
        H.Modify();
        H.Get('X');
        H.TestField(OpenLines, 0);
    end;
}
"#;

    /// The FlowField steps of the Business Central 29 run on the CDX demo
    /// tenant on 2026-11-28 (review-loop round-02/checks-A5.md, "D3"), with
    /// `OpenLines` for `Balance` and 2 lines for head A in place of 7. Each
    /// procedure returns the value after each step, separated by spaces.
    const FLOW_ASSIGN_TESTS: &str = r#"codeunit 50114 "Flow Assign Tests"
{
    procedure HeadA(): Text
    var
        H: Record Hdr;
        L: Record Line;
        T: Text;
    begin
        L.DocNo := 'A';
        L.LineNo := 1;
        L.Insert();
        L.LineNo := 2;
        L.Insert();
        H.Init();
        H.No := 'B';
        H.Insert();
        H.Init();
        H.No := 'A';
        H.OpenLines := 100;
        T := Format(H.OpenLines);
        H.Insert();
        T += ' ' + Format(H.OpenLines);
        H.Get('A');
        T += ' ' + Format(H.OpenLines);
        H.CalcFields(OpenLines);
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Modify();
        T += ' ' + Format(H.OpenLines);
        H.FindFirst();
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        T += ' ' + Format(H.OpenLines);
        if H.Next() <> 1 then
            exit('no next');
        T += ' ' + H.No + Format(H.OpenLines);
        if H.Next(-1) <> -1 then
            exit('no previous');
        T += ' ' + H.No + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Init();
        T += ' ' + Format(H.OpenLines);
        exit(T);
    end;

    procedure HeadC(): Text
    var
        H: Record Hdr;
        T: Text;
    begin
        H.Init();
        H.No := 'C';
        H.OpenLines := 100;
        H.Insert();
        T := Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Modify();
        T += ' ' + Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.CalcFields(OpenLines);
        T += ' ' + Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 55;
        H.Modify();
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        exit(T);
    end;

    procedure TempHeadA(): Text
    var
        H: Record Hdr temporary;
        L: Record Line;
        T: Text;
    begin
        L.DocNo := 'A';
        L.LineNo := 1;
        L.Insert();
        L.LineNo := 2;
        L.Insert();
        H.Init();
        H.No := 'B';
        H.Insert();
        H.Init();
        H.No := 'A';
        H.OpenLines := 100;
        T := Format(H.OpenLines);
        H.Insert();
        T += ' ' + Format(H.OpenLines);
        H.Get('A');
        T += ' ' + Format(H.OpenLines);
        H.CalcFields(OpenLines);
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Modify();
        T += ' ' + Format(H.OpenLines);
        H.FindFirst();
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        T += ' ' + Format(H.OpenLines);
        if H.Next() <> 1 then
            exit('no next');
        T += ' ' + H.No + Format(H.OpenLines);
        if H.Next(-1) <> -1 then
            exit('no previous');
        T += ' ' + H.No + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Init();
        T += ' ' + Format(H.OpenLines);
        exit(T);
    end;

    procedure TempHeadC(): Text
    var
        H: Record Hdr temporary;
        T: Text;
    begin
        H.Init();
        H.No := 'C';
        H.OpenLines := 100;
        H.Insert();
        T := Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Modify();
        T += ' ' + Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.CalcFields(OpenLines);
        T += ' ' + Format(H.OpenLines);
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 55;
        H.Modify();
        H.Get('C');
        T += ' ' + Format(H.OpenLines);
        exit(T);
    end;

    procedure HeadD(): Text
    var
        H: Record Hdr;
    begin
        exit(StepsD(H));
    end;

    procedure TempHeadD(): Text
    var
        H: Record Hdr temporary;
    begin
        exit(StepsD(H));
    end;

    local procedure StepsD(var H: Record Hdr): Text
    var
        T: Text;
    begin
        H.Init();
        H.No := 'D';
        H.OpenLines := 100;
        T := Format(H.OpenLines);
        H.Insert(true);
        T += ' ' + Format(H.OpenLines);
        H.OpenLines := 100;
        H.Modify(true);
        T += ' ' + Format(H.OpenLines);
        H.Get('D');
        T += ' ' + Format(H.OpenLines);
        exit(T);
    end;

    procedure ValidateReadsBack(): Integer
    var
        H: Record Hdr;
    begin
        H.Init();
        H.No := 'A';
        H.Validate(OpenLines, 5);
        exit(H.OpenLines);
    end;

    local procedure SetupA(var H: Record Hdr)
    var
        L: Record Line;
    begin
        L.DocNo := 'A';
        L.LineNo := 1;
        L.Insert();
        L.LineNo := 2;
        L.Insert();
        H.Init();
        H.No := 'A';
        H.Insert();
    end;

    procedure TestFieldAfterAssign()
    var
        H: Record Hdr;
    begin
        SetupA(H);
        H.OpenLines := 100;
        H.TestField(OpenLines, 100);
    end;

    procedure TestFieldAssignedAfterCalcFields()
    var
        H: Record Hdr;
    begin
        SetupA(H);
        H.OpenLines := 100;
        H.CalcFields(OpenLines);
        H.TestField(OpenLines, 100);
    end;

    procedure TestFieldCalculatedAfterCalcFields()
    var
        H: Record Hdr;
    begin
        SetupA(H);
        H.OpenLines := 100;
        H.CalcFields(OpenLines);
        H.TestField(OpenLines, 2);
    end;
}
"#;

    #[test]
    fn assigned_flowfield_reads_back_until_the_next_read() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowAssignTests.al", FLOW_ASSIGN_TESTS),
        ];
        let run = |proc: &str| run_sources(&sources, "Flow Assign Tests", proc);
        // Steps 01 to 10 of the checks table, normal record.
        assert_eq!(
            ok(run("HeadA")),
            Value::Text("100 100 0 2 100 0 100 B0 A0 0".to_string())
        );
        // Steps 20 to 26, normal record. Head C has no lines.
        assert_eq!(
            ok(run("HeadC")),
            Value::Text("100 0 100 0 0 0 0".to_string())
        );
        // Steps 27 to 30, Insert(true) and Modify(true) on a normal record.
        assert_eq!(ok(run("HeadD")), Value::Text("100 100 100 0".to_string()));
        assert_eq!(ok(run("ValidateReadsBack")), Value::Integer(5));
        // Steps 11 to 13.
        assert!(matches!(run("TestFieldAfterAssign"), Eval::Normal(_)));
        match run("TestFieldAssignedAfterCalcFields") {
            Eval::Error(error) => assert!(
                error.message.contains("must be equal to '100'")
                    && error.message.contains("Current value is '2'"),
                "unexpected message: {}",
                error.message
            ),
            other => panic!("expected a TestField error, got {other:?}"),
        }
        assert!(matches!(
            run("TestFieldCalculatedAfterCalcFields"),
            Eval::Normal(_)
        ));
    }

    /// The temporary record column of the same steps: Insert stores zero, and
    /// Modify stores the assigned value, which later reads return.
    #[test]
    fn temporary_record_stores_an_assigned_flowfield_on_modify_only() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowAssignTests.al", FLOW_ASSIGN_TESTS),
        ];
        let run = |proc: &str| run_sources(&sources, "Flow Assign Tests", proc);
        // Steps 01 to 10.
        assert_eq!(
            ok(run("TempHeadA")),
            Value::Text("100 0 0 2 100 100 100 B0 A100 0".to_string())
        );
        // Steps 20 to 26.
        assert_eq!(
            ok(run("TempHeadC")),
            Value::Text("0 0 100 100 0 100 55".to_string())
        );
        // Steps 27 to 30.
        assert_eq!(
            ok(run("TempHeadD")),
            Value::Text("100 0 100 100".to_string())
        );
    }

    #[test]
    fn flowfield_is_zero_until_calcfields() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowTests.al", FLOW_TESTS),
        ];
        // The line exists, but the FlowField reads zero until CalcFields runs.
        assert_eq!(
            ok(run_sources(&sources, "Flow Tests", "OpenLinesBeforeCalc")),
            Value::Integer(0)
        );
        assert_eq!(
            ok(run_sources(&sources, "Flow Tests", "OpenLinesAfterCalc")),
            Value::Integer(1)
        );
        // Get reloads the row without FlowField values, so the calculation is gone.
        assert_eq!(
            ok(run_sources(
                &sources,
                "Flow Tests",
                "OpenLinesAfterCalcThenGet"
            )),
            Value::Integer(0)
        );
    }

    // TestField reads what a plain read reads: zero for a FlowField that Get
    // reloaded without a calculation, not the value Modify stored in the row.
    #[test]
    fn testfield_reads_an_uncalculated_flowfield_as_zero() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowTests.al", FLOW_TESTS),
        ];
        match run_sources(&sources, "Flow Tests", "TestFieldOnUncalculatedFlowField") {
            Eval::Error(error) => assert!(
                error.message.contains("must have a value"),
                "unexpected message: {}",
                error.message
            ),
            other => panic!("expected an interpreter error, got {other:?}"),
        }
        match run_sources(
            &sources,
            "Flow Tests",
            "TestFieldWithValueOnUncalculatedFlowField",
        ) {
            Eval::Normal(_) => {}
            other => panic!("expected Eval::Normal, got {other:?}"),
        }
    }

    // Modify writes the calculated value into the row. Get must not keep it.
    #[test]
    fn flowfield_is_zero_after_get_reloads_a_row_that_stores_a_value() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowTests.al", FLOW_TESTS),
        ];
        assert_eq!(
            ok(run_sources(
                &sources,
                "Flow Tests",
                "OpenLinesStoredThenGet"
            )),
            Value::Integer(0)
        );
    }

    // FindFirst loads a row the same way, so it must drop the calculation too.
    #[test]
    fn flowfield_is_zero_after_find_first_loads_a_row_that_stores_a_value() {
        let sources = [
            ("/ws/Hdr.al", FLOW_HDR_TABLE),
            ("/ws/Line.al", FLOW_LINE_TABLE),
            ("/ws/FlowTests.al", FLOW_TESTS),
        ];
        assert_eq!(
            ok(run_sources(
                &sources,
                "Flow Tests",
                "OpenLinesStoredThenFindFirst"
            )),
            Value::Integer(0)
        );
    }
}
