//! The error texts and codes Business Central gives for record operations,
//! built from the table's and fields' captions (server rows `rec.*` in
//! `tests/fixtures/runtime_server.txt`).

use crate::interpreter::dispatch::{render_value, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;
use crate::mock::record::{FieldNo, FilterSource, RecordView};

use super::store::RecordStore;

/// A key or filter value as the server writes it in an error text: a number
/// without thousands separators, anything else as `Format` shows it.
pub(super) fn plain_value_text(value: &Value) -> String {
    match value {
        Value::Integer(number) | Value::BigInteger(number) => number.to_string(),
        Value::Decimal(decimal) => decimal.normalize().to_string(),
        other => render_value(other),
    }
}

/// The primary key fields of the view's buffer with their values. A key
/// field never assigned has its type's default.
pub(super) fn buffer_key(store: &RecordStore, view: &RecordView) -> Vec<(FieldNo, Value)> {
    store
        .record
        .primary_key_fields()
        .iter()
        .map(|&field| {
            let value = store
                .record
                .field_get_in(view, field)
                .or_else(|| store.field_defaults.get(&field))
                .cloned()
                .unwrap_or(Value::Empty);
            (field, value)
        })
        .collect()
}

/// `No. Cap='A',Line No. Cap='10000'`: the identification part of a
/// missing or duplicate record error.
fn identification(store: &RecordStore, key: &[(FieldNo, Value)]) -> String {
    key.iter()
        .map(|(field, value)| {
            format!(
                "{}='{}'",
                store.captions.field(*field),
                plain_value_text(value)
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Get, Modify, Delete, Rename or `Find('=')` of a key the table does not hold.
pub(super) fn record_not_found(store: &RecordStore, key: &[(FieldNo, Value)]) -> Eval {
    crate::interpreter::coded_error(
        format!(
            "The {} does not exist. Identification fields and values: {}",
            store.captions.table(),
            identification(store, key)
        ),
        "DB:RecordNotFound",
    )
}

/// Insert or Rename to a key the table already holds.
pub(super) fn record_exists(store: &RecordStore, key: &[(FieldNo, Value)]) -> Eval {
    crate::interpreter::coded_error(
        format!(
            "The record in table {} already exists. Identification fields and values: {}",
            store.captions.table(),
            identification(store, key)
        ),
        "DB:RecordExists",
    )
}

/// A filter as `GetFilter` and the error texts show it.
pub(super) fn filter_text(source: &FilterSource) -> String {
    let bound = |v: &Value| crate::mock::filter::quote_operand(&plain_value_text(v));
    match source {
        FilterSource::Range(low, high) if low == high => bound(low),
        FilterSource::Range(low, high) => {
            format!("{}..{}", bound(low), bound(high))
        }
        FilterSource::Text(text) => text.clone(),
    }
}

/// `No. Cap: X, Qty: 5`: each filtered field of the view by its caption.
pub(super) fn filters_text(store: &RecordStore, view: &RecordView) -> String {
    store
        .record
        .filter_sources_in(view)
        .iter()
        .map(|(field, source)| format!("{}: {}", store.captions.field(*field), filter_text(source)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A FindFirst, FindLast, FindSet or `Find('-')` that finds no row: the
/// table is empty, or no row is within the view's filters.
pub(super) fn nothing_found(store: &RecordStore, view: &RecordView) -> Eval {
    let filters = filters_text(store, view);
    if filters.is_empty() {
        crate::interpreter::coded_error(
            format!("The {} table is empty.", store.captions.table()),
            "DB:TableIsEmpty",
        )
    } else {
        crate::interpreter::coded_error(
            format!(
                "There is no {} within the filter.\r\n\r\nFilters: {filters}",
                store.captions.table()
            ),
            "DB:NothingInsideFilter",
        )
    }
}

/// A field value as an error text shows it: an Option or enum value by the
/// caption the field's declaration gives its member.
pub(super) fn shown_field_value(
    store: &RecordStore,
    field: FieldNo,
    value: &Value,
    ctx: &DispatchCtx,
) -> String {
    let value = match (value, store.field_defaults.get(&field)) {
        (
            Value::Option {
                ordinal, member, ..
            },
            Some(Value::Option { type_name, .. }),
        ) => Value::Option {
            type_name: type_name.clone(),
            member: member.clone(),
            ordinal: *ordinal,
        },
        _ => value.clone(),
    };
    match &value {
        Value::Option { .. } => crate::interpreter::enums::display_text(ctx, &value)
            .unwrap_or_else(|_| render_value(&value)),
        other => render_value(other),
    }
}

/// `No. Cap=A, Line No. Cap=10000`: the key part of a TestField error.
fn testfield_key(store: &RecordStore, view: &RecordView) -> String {
    buffer_key(store, view)
        .iter()
        .map(|(field, value)| {
            format!(
                "{}={}",
                store.captions.field(*field),
                plain_value_text(value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `TestField(Field)` on a field at its type's zero. An Option or enum field
/// names the member it must not be.
pub(super) fn testfield_empty(
    store: &RecordStore,
    view: &RecordView,
    field: FieldNo,
    current: &Value,
    ctx: &DispatchCtx,
) -> Eval {
    let table = store.captions.table();
    let caption = store.captions.field(field);
    let key = testfield_key(store, view);
    let message = if matches!(current, Value::Option { .. }) {
        format!(
            "{caption} must not be {} in {table}: {key}",
            shown_field_value(store, field, current, ctx)
        )
    } else {
        format!("{caption} must have a value in {table}: {key}. It cannot be zero or empty.")
    };
    crate::interpreter::coded_error(message, "TestField")
}

/// `TestField(Field, Value)` on a field that holds another value. The server
/// text has two spaces before `in`.
pub(super) fn testfield_wrong(
    store: &RecordStore,
    view: &RecordView,
    field: FieldNo,
    (expected, current): (&Value, &Value),
    ctx: &DispatchCtx,
) -> Eval {
    crate::interpreter::coded_error(
        format!(
            "{} must be equal to '{}'  in {}: {}. Current value is '{}'.",
            store.captions.field(field),
            shown_field_value(store, field, expected, ctx),
            store.captions.table(),
            testfield_key(store, view),
            shown_field_value(store, field, current, ctx)
        ),
        "TestField",
    )
}

/// `FieldError(Field[, Text])`. Without a text the server says the field
/// must be specified, or must not be its current value.
pub(super) fn field_error(
    store: &RecordStore,
    view: &RecordView,
    field: FieldNo,
    text: Option<&str>,
    ctx: &DispatchCtx,
) -> Eval {
    let caption = store.captions.field(field);
    let current = store
        .record
        .field_get_in(view, field)
        .or_else(|| store.field_defaults.get(&field))
        .cloned()
        .unwrap_or(Value::Empty);
    let shown = shown_field_value(store, field, &current, ctx);
    let head = match text {
        Some(text) => format!("{caption} {text}"),
        None if shown.is_empty() => format!("You must specify {caption}"),
        None => format!("{caption} must not be {shown}"),
    };
    crate::interpreter::coded_error(
        format!(
            "{head} in {} {}.",
            store.captions.table(),
            identification(store, &buffer_key(store, view))
        ),
        "NCLCSRTS:TableErrorStr",
    )
}
