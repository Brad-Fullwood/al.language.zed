//! `Validate`, `TestField`, `ModifyAll`, `CalcSums`, `CalcFields` and
//! FlowField evaluation.
//!
//! [`validate_relation`] also answers the test router's question of whether
//! a field's `TableRelation` is one the local runtime can check, so the two
//! cannot disagree on what needs live Business Central.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use al_syntax::IdentifierText;
use tree_sitter::Node;

use crate::interpreter::dispatch::DispatchCtx;
use crate::interpreter::eval_error;
use crate::interpreter::eval_expr::eval_expr;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::Value;
use crate::mock::calcformula_parser::{CalcFormula, FormulaType, WhereValue};
use crate::mock::filter;
use crate::mock::record::{FieldNo, FlowAgg, FlowFilter, PrimaryKey, Row};

use super::crud::{write_all, RecordWrite};
use super::field_access::{read_buffer_field, record_value_on, visible_field_value, x_rec_of};
use super::helpers::node_text;
use super::messages;
use super::store::{ensure_store, RecordStore, TableRef};
use super::table_meta::load_table_meta;

/// `Rec.Validate(Field[, Value])` — assign the field (when a value is given),
/// check its TableRelation, then run its OnValidate trigger with the record
/// as it was before as `xRec`.
pub(super) fn dispatch_validate(
    table: &TableRef,
    handle: u64,
    nodes: &[Node<'_>],
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let (field_node, value_node) = match nodes {
        [field] => (*field, None),
        [field, value] => (*field, Some(*value)),
        _ => return eval_error("Validate expects (Field[, Value])"),
    };
    let field_name = node_text(field_node, source)
        .unquote_identifier()
        .into_owned();
    let value = match value_node.map(|node| eval_expr(node, source, stack, ctx)) {
        None => None,
        Some(Eval::Normal(value)) => Some(value),
        Some(other) => return other,
    };
    let key = match ensure_store(ctx, table) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };
    let field_no = match ctx.records[&key].resolve_field(&field_name) {
        Ok(field_no) => field_no,
        Err(error) => return eval_error(format!("Validate: {error}")),
    };
    let x_rec = x_rec_of(table, handle, false, ctx);
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    if let Some(value) = value {
        let coerced = match store.coerce_to_field(field_no, value) {
            Ok(value) => value,
            Err(error) => return eval_error(format!("Validate: {error}")),
        };
        let mut view = store.take_view(handle);
        store.record.field_set_in(&mut view, field_no, coerced);
        // An assigned FlowField holds its value in the buffer until the next read.
        if store.flowfields.contains_key(&field_no) {
            view.mark_calculated(field_no);
        }
        store.put_view(handle, view);
    }
    let store = ctx.records.get(&key).expect("store just ensured");
    let current = read_buffer_field(store, handle, field_no);
    let blank = store
        .field_defaults
        .get(&field_no)
        .is_some_and(|default| *default == current);
    if !blank {
        if let Err(error) = check_table_relation(&table.name, &field_name, &current, ctx) {
            return error;
        }
    }
    let validate_event = |event: &str, stack: &mut ScopeStack, ctx: &mut DispatchCtx| {
        let mut values = vec![
            record_value_on(table, handle),
            x_rec.clone(),
            Value::Integer(0),
        ];
        crate::interpreter::dispatch::events::raise(
            "table",
            &table.name,
            event,
            &field_name,
            &["Rec", "xRec", "CurrFieldNo"],
            &mut values,
            None,
            stack,
            ctx,
        )
    };
    if let Err(error) = validate_event("OnBeforeValidateEvent", stack, ctx) {
        return error;
    }
    if let Some(error @ Eval::Error(_)) = crate::interpreter::dispatch::table_code::run_table_code(
        record_value_on(table, handle),
        x_rec.clone(),
        crate::interpreter::dispatch::table_code::TableCode::FieldTrigger {
            field: &field_name,
            trigger: "OnValidate",
        },
        Vec::new(),
        stack,
        ctx,
    ) {
        return error;
    }
    match validate_event("OnAfterValidateEvent", stack, ctx) {
        Ok(()) => Eval::Normal(Value::Empty),
        Err(error) => error,
    }
}

/// How `Validate` checks field `field_name` of table `table_name` against
/// its `TableRelation`: `Ok(None)` without one, `Ok(Some((table, field)))`
/// naming the related table and, when the relation names one, its field
/// (otherwise its single primary-key field). `Err` says why the check needs
/// live BC: a conditional or filtered relation, a related table outside the
/// workspace, or a composite key with no field named. The test router asks
/// the same question, so the two cannot disagree.
pub fn validate_relation(
    source: &dyn al_types::ProcedureSource,
    table_name: &str,
    field_name: &str,
) -> Result<Option<(String, Option<String>)>, String> {
    let relation = source
        .find_object_of_kind(table_name, &["table"])
        .and_then(|path| {
            let (text, tree) = source.get_cached_parse(&path)?;
            crate::interpreter::dispatch::table_code::table_relation_in(
                tree.root_node(),
                text.as_bytes(),
                table_name,
                field_name,
            )
        });
    let Some(relation) = relation else {
        return Ok(None);
    };
    let Some((target, target_field)) =
        crate::interpreter::dispatch::table_code::relation_target(&relation)
    else {
        return Err(format!(
            "the TableRelation of {field_name} ('{relation}') needs live Business Central to check"
        ));
    };
    let meta = load_table_meta(source, &target).map_err(|_| {
        format!(
            "{field_name} relates to table '{target}', which is not in the workspace; \
             checking it needs live Business Central"
        )
    })?;
    match &target_field {
        Some(name) if !meta.field_by_name.contains_key(&name.identifier_key()) => Err(format!(
            "{field_name} relates to field '{name}', which table '{target}' does not declare"
        )),
        None if meta.pk_fields.len() != 1 => Err(format!(
            "{field_name} relates to table '{target}' by a composite key; \
             checking it needs live Business Central"
        )),
        _ => Ok(Some((target, target_field))),
    }
}

/// BC's Validate refuses a value its field's `TableRelation` does not
/// contain. Checks the value exists in the related workspace table, or
/// says why that needs live BC (see [`validate_relation`]). A value the
/// related table lacks is BC's error. A relation the local runtime cannot
/// check is a local runtime gap.
fn check_table_relation(
    table_name: &str,
    field_name: &str,
    value: &Value,
    ctx: &mut DispatchCtx,
) -> Result<(), Eval> {
    let gap = |reason: String| crate::interpreter::unsupported_error(format!("Validate: {reason}"));
    let source = Arc::clone(&ctx.source);
    let Some((target, target_field)) =
        validate_relation(&*source, table_name, field_name).map_err(gap)?
    else {
        return Ok(());
    };
    let key = ensure_store(ctx, &TableRef::persistent(target.clone())).map_err(gap)?;
    let store = ctx.records.get(&key).expect("store just ensured");
    let related_field = match &target_field {
        Some(name) => store.resolve_field(name).map_err(gap)?,
        None => store.record.primary_key_fields()[0],
    };
    let related_value = store
        .coerce_to_field(related_field, value.clone())
        .map_err(eval_error)?;
    let mut view = store.record.new_view();
    store.record.set_range_in(
        &mut view,
        related_field,
        related_value.clone(),
        related_value,
    );
    if store.record.count_in(&view) == 0 {
        let related_table = store.captions.table().to_string();
        let key = ensure_store(ctx, &TableRef::persistent(table_name.to_string())).map_err(gap)?;
        let store = ctx.records.get(&key).expect("store just ensured");
        let field_caption = store
            .resolve_field(field_name)
            .map(|field| store.captions.field(field))
            .unwrap_or_else(|_| field_name.to_string());
        return Err(crate::interpreter::coded_error(
            format!(
                "The field {field_caption} of table {} contains a value ({}) that cannot be found in the related table ({related_table}).",
                store.captions.table(),
                crate::interpreter::dispatch::render_value(value)
            ),
            "DB:PrimRecordNotFound",
        ));
    }
    Ok(())
}

/// `Rec.TestField(Field[, Value])` — raise unless `Field` has a value (is
/// not its type's zero) or, with `Value`, equals it.
pub(super) fn dispatch_testfield(
    table: &TableRef,
    handle: u64,
    nodes: &[Node<'_>],
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let (field_node, expected_node) = match nodes {
        [field] => (*field, None),
        [field, expected] => (*field, Some(*expected)),
        _ => return eval_error("TestField expects (Field[, Value])"),
    };
    let expected = match expected_node.map(|node| eval_expr(node, source, stack, ctx)) {
        None => None,
        Some(Eval::Normal(value)) => Some(value),
        Some(other) => return other,
    };
    let key = match ensure_store(ctx, table) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let field_name = node_text(field_node, source)
        .unquote_identifier()
        .into_owned();
    let field_no = match store.resolve_field(&field_name) {
        Ok(field_no) => field_no,
        Err(error) => return eval_error(format!("TestField: {error}")),
    };
    let default = store
        .field_defaults
        .get(&field_no)
        .cloned()
        .unwrap_or(Value::Empty);
    let current = visible_field_value(store, handle, field_no);
    let store = ctx.records.get(&key).expect("store just ensured");
    let fresh_view;
    let view = match store.views.get(&handle) {
        Some(view) => view,
        None => {
            fresh_view = store.record.new_view();
            &fresh_view
        }
    };
    match expected {
        None if current == default || matches!(current, Value::Empty | Value::Null) => {
            messages::testfield_empty(store, view, field_no, &current, ctx)
        }
        None => Eval::Normal(Value::Empty),
        Some(expected) => match store.coerce_to_field(field_no, expected) {
            Ok(expected) if expected == current => Eval::Normal(Value::Empty),
            Ok(expected) => {
                messages::testfield_wrong(store, view, field_no, (&expected, &current), ctx)
            }
            Err(error) => eval_error(format!("TestField: {error}")),
        },
    }
}

/// `Rec.ModifyAll(Field, Value[, RunTrigger])` — set `Field` on every row the
/// view's filters select.
pub(super) fn dispatch_modifyall(
    table: &TableRef,
    handle: u64,
    nodes: &[Node<'_>],
    source: &[u8],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let (field_node, value_node) = match nodes {
        [field, value] | [field, value, _] => (*field, *value),
        _ => return eval_error("ModifyAll expects (Field, Value[, RunTrigger])"),
    };
    let value = match eval_expr(value_node, source, stack, ctx) {
        Eval::Normal(value) => value,
        other => return other,
    };
    let run_trigger = match nodes.get(2) {
        None => false,
        Some(node) => match eval_expr(*node, source, stack, ctx) {
            Eval::Normal(Value::Boolean(flag)) => flag,
            Eval::Normal(_) => return eval_error("ModifyAll: RunTrigger must be a Boolean"),
            other => return other,
        },
    };
    let key = match ensure_store(ctx, table) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let field_no = match store.resolve_field(&node_text(field_node, source)) {
        Ok(field_no) => field_no,
        Err(error) => return eval_error(format!("ModifyAll: {error}")),
    };
    let value = match store.coerce_to_field(field_no, value) {
        Ok(value) => value,
        Err(error) => return eval_error(format!("ModifyAll: {error}")),
    };
    write_all(
        table,
        handle,
        (RecordWrite::Modify, run_trigger),
        Some((field_no, value)),
        stack,
        ctx,
    )
}

pub(super) fn dispatch_calcsums(
    table: &TableRef,
    handle: u64,
    nodes: &[Node<'_>],
    source: &[u8],
    ctx: &mut DispatchCtx,
) -> Eval {
    if nodes.is_empty() {
        return eval_error("CalcSums: requires at least one field");
    }
    let key = match ensure_store(ctx, table) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let mut view = store.take_view(handle);
    for node in nodes {
        let name = node_text(*node, source);
        let result = store
            .resolve_field(&name)
            .map_err(|error| format!("CalcSums: {error}"))
            .and_then(|field_no| {
                store
                    .record
                    .calc_sum_in(&view, field_no)
                    .map(|total| (field_no, total))
                    .map_err(|error| format!("CalcSums: {error}"))
            });
        match result {
            Ok((field_no, total)) => store.record.field_set_in(&mut view, field_no, total),
            Err(error) => {
                store.put_view(handle, view);
                return eval_error(error);
            }
        }
    }
    store.put_view(handle, view);
    Eval::Normal(Value::Empty)
}

/// `Rec.CalcFields(F1, F2, …)` evaluates each named FlowField and stores the
/// result in the current buffer. A normal field raises the AL error BC raises
/// (checks-A5.md round 4, D3), and a FlowField whose formula the local runtime
/// cannot calculate gives the unsupported error.
pub(super) fn dispatch_calcfields(
    table: &TableRef,
    handle: u64,
    nodes: &[Node<'_>],
    source: &[u8],
    ctx: &mut DispatchCtx,
) -> Eval {
    if nodes.is_empty() {
        return eval_error("CalcFields: requires at least one FlowField");
    }
    let key = match ensure_store(ctx, table) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };
    // Resolve each field name to its number + formula up front (one borrow).
    let targets: Vec<(FieldNo, super::table_meta::FlowDef)> = {
        let store = ctx.records.get_mut(&key).expect("store just ensured");
        let mut targets = Vec::with_capacity(nodes.len());
        for node in nodes {
            let name = node_text(*node, source);
            let field_no = match store.resolve_field(&name) {
                Ok(field_no) => field_no,
                Err(error) => return eval_error(format!("CalcFields: {error}")),
            };
            let Some(formula) = store.flowfields.get(&field_no).cloned() else {
                return eval_error(format!(
                    "The {} field in the {} table must be a FlowField.",
                    super::store::field_part(&name),
                    store.record.table_name
                ));
            };
            targets.push((field_no, formula));
        }
        targets
    };
    for (field_no, formula) in targets {
        let formula = match formula {
            Ok(formula) => formula,
            Err(reason) => return crate::interpreter::unsupported_error(reason),
        };
        match eval_flowfield(ctx, &key, handle, &formula) {
            Eval::Normal(v) => {
                let store = ctx.records.get_mut(&key).expect("store just ensured");
                let mut view = store.take_view(handle);
                store.record.field_set_in(&mut view, field_no, v);
                view.mark_calculated(field_no);
                store.put_view(handle, view);
            }
            other => return other,
        }
    }
    Eval::Normal(Value::Empty)
}

/// Evaluate a FlowField `CalcFormula` for the record whose store is `current_key`.
///
/// Resolves the `WHERE` clause (`CONST`/`FIELD`/`FILTER`), then aggregates over
/// the referenced table's store via [`crate::mock::record::MockRecord::calc_flow`]. `FIELD(...)`
/// references read the *calculating* record's current buffer; the aggregation
/// and the constrained fields are resolved against the *referenced* table.
pub(super) fn eval_flowfield(
    ctx: &mut DispatchCtx,
    current_key: &str,
    handle: u64,
    formula: &CalcFormula,
) -> Eval {
    eval_flowfield_with(ctx, current_key, formula, |store, field| {
        read_buffer_field(store, handle, field)
    })
}

#[cfg(test)]
thread_local! {
    static FLOWFIELD_EVALUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of FlowField formulas evaluated on this thread, for tests that
/// count the work a loop does.
#[cfg(test)]
pub(crate) fn flowfield_evaluations() -> usize {
    FLOWFIELD_EVALUATIONS.with(std::cell::Cell::get)
}

/// Evaluate `formula` with each `FIELD(...)` value read by `field_value` from
/// the calculating record's store `current_key`.
fn eval_flowfield_with(
    ctx: &mut DispatchCtx,
    current_key: &str,
    formula: &CalcFormula,
    field_value: impl Fn(&RecordStore, FieldNo) -> Value,
) -> Eval {
    #[cfg(test)]
    FLOWFIELD_EVALUATIONS.with(|count| count.set(count.get() + 1));
    // 1. Resolve any FIELD(...) references against the calculating record
    //    first, before borrowing the referenced store (they may be the same
    //    store for a self-referencing FlowField).
    let field_values: Vec<Option<Value>> = {
        let store = ctx.records.get(current_key).expect("store just ensured");
        let mut values = Vec::with_capacity(formula.where_clause.len());
        for condition in &formula.where_clause {
            let value = match &condition.value {
                WhereValue::Field(name) => {
                    let f = match store.resolve_field(name) {
                        Ok(field_no) => field_no,
                        Err(error) => return eval_error(format!("FlowField: {error}")),
                    };
                    Some(field_value(store, f))
                }
                _ => None,
            };
            values.push(value);
        }
        values
    };

    // 2. Ensure the referenced table's store exists. A FlowField aggregates the
    //    referenced table itself, so it reads the persistent store even when
    //    the calculating record is temporary.
    let ref_key = match ensure_store(ctx, &TableRef::persistent(&formula.table_name)) {
        Ok(k) => k,
        Err(e) => return crate::interpreter::unsupported_error(e),
    };

    // BC fails a `-Count` FlowField on an Integer field with a cast error the
    // AL code cannot catch (checks-A5.md C8 row 1), so there is no value to copy.
    if formula.negate && formula.formula_type == FormulaType::Count {
        return crate::interpreter::unsupported_error("a FlowField with CalcFormula '-Count'");
    }
    let agg = match formula.formula_type {
        FormulaType::Sum => FlowAgg::Sum,
        FormulaType::Average => FlowAgg::Average,
        FormulaType::Min => FlowAgg::Min,
        FormulaType::Max => FlowAgg::Max,
        FormulaType::Count => FlowAgg::Count,
        FormulaType::Exist => FlowAgg::Exist,
        FormulaType::Lookup => FlowAgg::Lookup,
        FormulaType::Linked => {
            return crate::interpreter::unsupported_error("a FlowField with CalcFormula 'Linked'");
        }
    };

    // 3. Resolve the target + condition fields against the referenced table and
    //    build the resolved conditions.
    let store = ctx.records.get_mut(&ref_key).expect("store just ensured");
    let target = match formula.field_name.as_deref() {
        Some(name) => match store.resolve_field(name) {
            Ok(field_no) => Some(field_no),
            Err(error) => return eval_error(format!("FlowField target: {error}")),
        },
        None => None,
    };

    let mut conditions: Vec<(FieldNo, FlowFilter)> = Vec::new();
    for (i, cond) in formula.where_clause.iter().enumerate() {
        let field_no = match store.resolve_field(&cond.field) {
            Ok(field_no) => field_no,
            Err(error) => return eval_error(format!("FlowField condition: {error}")),
        };
        let filt = match &cond.value {
            WhereValue::Const(s) => FlowFilter::Eq(parse_scalar(s)),
            WhereValue::Field(_) => FlowFilter::Eq(field_values[i].clone().unwrap_or(Value::Empty)),
            WhereValue::Filter(expr) => match filter::parse(expr) {
                Ok(parsed) => FlowFilter::Expr(parsed),
                Err(e) => return eval_error(format!("FlowField filter '{expr}': {e}")),
            },
        };
        conditions.push((field_no, filt));
    }

    match store.record.calc_flow(&conditions, target, agg) {
        Ok(value) if formula.negate => negate_flow_value(&formula.formula_type, value),
        Ok(value) => Eval::Normal(value),
        Err(error) => eval_error(format!("FlowField calculation failed: {error}")),
    }
}

/// Apply the leading minus of a `-Sum(...)` style formula, as BC does
/// (checks-A5.md C7, C8): Sum, Average, Min and Max are negated, Exist is
/// inverted and Lookup ignores the minus.
fn negate_flow_value(formula_type: &FormulaType, value: Value) -> Eval {
    let overflow = || eval_error("FlowField calculation failed: arithmetic overflow");
    match (formula_type, value) {
        (FormulaType::Lookup, value) => Eval::Normal(value),
        (FormulaType::Exist, Value::Boolean(b)) => Eval::Normal(Value::Boolean(!b)),
        (_, Value::Integer(n)) => n
            .checked_neg()
            .map_or_else(overflow, |n| Eval::Normal(Value::Integer(n))),
        (_, Value::BigInteger(n)) => n
            .checked_neg()
            .map_or_else(overflow, |n| Eval::Normal(Value::BigInteger(n))),
        (_, Value::Decimal(d)) => Eval::Normal(Value::Decimal(-d)),
        (_, Value::Duration(n)) => n
            .checked_neg()
            .map_or_else(overflow, |n| Eval::Normal(Value::Duration(n))),
        (_, other) => crate::interpreter::unsupported_error(format!(
            "a negated FlowField with a {} result",
            other.type_name()
        )),
    }
}

/// Before a method that reads the filters of view `handle`, calculate every
/// FlowField those filters name for each stored row and hand the values to the
/// view, so the filters test the value BC calculates per row (checks-A5.md
/// round 3, C2). `FIELD(...)` values come from the row itself. With no filter
/// on a FlowField the view keeps none. Returns the error of a formula the
/// local runtime cannot calculate.
/// Whether a `Next` on the view `handle` walks its snapshot and so reads no
/// FlowField filter value.
pub(super) fn next_walks_snapshot(ctx: &DispatchCtx, table: &TableRef, handle: u64) -> bool {
    ctx.records.get(&table.key()).is_some_and(|store| {
        store
            .views
            .get(&handle)
            .is_some_and(|view| store.record.next_walks_snapshot(view))
    })
}

pub(super) fn refresh_flow_filter_values(
    ctx: &mut DispatchCtx,
    table: &TableRef,
    handle: u64,
) -> Result<(), Eval> {
    let key = ensure_store(ctx, table).map_err(crate::interpreter::unsupported_error)?;
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    let Some(view) = store.views.get_mut(&handle) else {
        return Ok(());
    };
    let fields: BTreeSet<FieldNo> = view
        .filtered_fields()
        .filter(|field| store.flowfields.contains_key(field))
        .collect();
    if fields.is_empty() {
        view.clear_flow_filter_values();
        return Ok(());
    }
    let mut formulas = Vec::with_capacity(fields.len());
    for field in &fields {
        match &store.flowfields[field] {
            Ok(formula) => formulas.push((*field, formula.clone())),
            Err(reason) => return Err(crate::interpreter::unsupported_error(reason)),
        }
    }
    let rows: Vec<(PrimaryKey, Row)> = store
        .record
        .stored_rows()
        .map(|(key, row)| (key.clone(), row.clone()))
        .collect();
    let mut by_key = BTreeMap::new();
    for (row_key, row) in rows {
        let mut values = Row::new();
        for (field, formula) in &formulas {
            let value = eval_flowfield_with(ctx, &key, formula, |store, f| {
                row.get(&f)
                    .filter(|value| !matches!(value, Value::Empty))
                    .or_else(|| store.field_defaults.get(&f))
                    .cloned()
                    .unwrap_or(Value::Empty)
            });
            match value {
                Eval::Normal(value) => values.insert(*field, value),
                other => return Err(other),
            };
        }
        by_key.insert(row_key, values);
    }
    let store = ctx.records.get_mut(&key).expect("store just ensured");
    if let Some(view) = store.views.get_mut(&handle) {
        view.set_flow_filter_values(fields, by_key);
    }
    Ok(())
}

/// Parse a `CONST(...)` literal into the most specific scalar `Value`. Matching
/// is type-tolerant downstream (see `FlowFilter::Eq`), so `Text` is a safe
/// fallback even when the referenced field is `Code`/`Option`.
fn parse_scalar(s: &str) -> Value {
    let t = s.trim();
    if let Ok(n) = t.parse::<i64>() {
        return Value::Integer(n);
    }
    if let Ok(d) = t.parse::<crate::interpreter::value::Decimal>() {
        return Value::Decimal(d);
    }
    // `WHERE(Flag = CONST(true))` — a Boolean constant, not text.
    if t.eq_ignore_ascii_case("true") {
        return Value::Boolean(true);
    }
    if t.eq_ignore_ascii_case("false") {
        return Value::Boolean(false);
    }
    Value::Text(t.to_string())
}
