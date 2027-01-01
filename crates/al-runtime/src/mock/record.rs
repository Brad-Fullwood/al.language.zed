//! Mock BC record table store.
//!
//! Each `MockRecord` is an independent in-memory table that mimics the BC
//! Record variable data-model: a `BTreeMap` keyed by composite primary key,
//! with per-field values and filter state for iteration.
//!
//! This module does **not** wire into the interpreter's `Value::Record(handle)`
//! semantics — the handle mapping is the interpreter's responsibility.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use thiserror::Error;

use crate::interpreter::value::{Decimal, Value};
use crate::mock::filter::{self, FilterExpr};

/// A field number, matching BC's integer field-number convention.
pub type FieldNo = i32;

pub type PrimaryKey = Vec<Value>;

pub type Row = BTreeMap<FieldNo, Value>;

/// The aggregation a FlowField `CalcFormula` performs over the referenced
/// table. `Linked` is intentionally absent — it is a record-relationship
/// marker, not an aggregation, so the interpreter does not model it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowAgg {
    Sum,
    Average,
    Min,
    Max,
    Count,
    Exist,
    Lookup,
}

/// One resolved `WHERE` condition for a FlowField calculation, already mapped
/// to a field number in *this* (the referenced) table.
#[derive(Debug, Clone)]
pub enum FlowFilter {
    /// Exact value match — a `CONST(...)` literal or a `FIELD(...)` reference
    /// resolved to the calculating record's current value. Compared
    /// type-tolerantly (numeric values numerically, `Text`/`Code`/`Option`
    /// textually and case-insensitively) so cross-type schemas still match,
    /// mirroring BC's value coercion inside FlowField filters.
    Eq(Value),
    /// A parsed BC filter expression from `FILTER(...)`.
    Expr(FilterExpr),
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum RecordError {
    #[error("record not found")]
    NotFound,
    #[error("duplicate primary key")]
    DuplicateKey,
    #[error("primary key field {0} has no value in current row")]
    MissingKeyField(FieldNo),
    #[error("end of set reached")]
    EndOfSet,
    #[error("filter parse error for field {0}: {1}")]
    FilterParse(FieldNo, String),
    #[error("{0} trigger execution requires live Business Central")]
    TriggerExecutionUnsupported(&'static str),
    #[error("arithmetic overflow while calculating FlowField {0}")]
    FlowArithmeticOverflow(&'static str),
    #[error("field {0} is part of the primary key; ModifyAll cannot change it")]
    PrimaryKeyModifyAll(FieldNo),
    /// The text Business Central 29 gives for `Find('')` and other invalid strings.
    #[error(
        "There is an invalid character in the Find expression '{0}'.  In Find expressions, you \
         can use =, >, and < in combinations, where each sign can only appear once, or you can \
         use - or +."
    )]
    InvalidFindDirection(String),
}

#[derive(Debug, Clone)]
enum FieldFilter {
    /// Exact single value (SetRange with lo == hi).
    Range(Value, Value),
    /// Parsed BC filter expression (SetFilter) and the text it was parsed from.
    Expr(FilterExpr, String),
}

/// What a field's filter was set from, for `GetFilter` and error texts.
#[derive(Debug, Clone, PartialEq)]
pub enum FilterSource {
    /// `SetRange` bounds, equal for a single value.
    Range(Value, Value),
    /// The `SetFilter` text after its placeholders were filled in.
    Text(String),
}

impl FieldFilter {
    fn matches(&self, value: &Value) -> bool {
        match self {
            // A `Code` cell compares
            // caselessly and a numeric cell numerically, so `SetRange("No.",
            // 'ABC')` matches a stored `'abc'` and cross-type `Text`/`Code`
            // bounds don't fall out via `Value`'s variant-tag ordering.
            FieldFilter::Range(lo, hi) => {
                field_cmp(value, lo).is_some_and(|o| o.is_ge())
                    && field_cmp(value, hi).is_some_and(|o| o.is_le())
            }
            FieldFilter::Expr(expr, _) => filter::matches(expr, value),
        }
    }
}

/// Compare a stored field `value` against a filter `bound` with BC field
/// semantics: numeric fields numerically (tolerant of Integer/Decimal mix),
/// a `Code` cell caselessly, a `Text` cell case-sensitively, and other scalars
/// by their natural order. A never-assigned cell (`Empty`) compares as the
/// typed zero of the bound (0 / "" / false / 0D), matching BC's default-value
/// semantics. Returns `None` when the two are not comparable.
fn field_cmp(value: &Value, bound: &Value) -> Option<std::cmp::Ordering> {
    if matches!(value, Value::Empty) && !matches!(bound, Value::Empty) {
        let zero = zero_like(bound)?;
        return field_cmp(&zero, bound);
    }
    if let (Some(x), Some(y)) = (as_number(value), as_number(bound)) {
        return Some(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (flow_text(value), flow_text(bound)) {
        return Some(if matches!(value, Value::Code(_)) {
            // Full Unicode folding, matching `normalize_key_value`. Folding only ASCII
            // here would make `SetRange('A', 'É')` reject a row the key index files
            // under `'É'`.
            x.to_uppercase().cmp(&y.to_uppercase())
        } else {
            crate::interpreter::value::text_cmp(&x, &y)
        });
    }
    // Same-variant non-string scalars (Date/Time/DateTime/Boolean/…).
    if std::mem::discriminant(value) == std::mem::discriminant(bound) {
        return Some(value.cmp(bound));
    }
    None
}

/// The typed zero value matching `bound`'s type, used to compare unset
/// (`Empty`) cells with BC's default-value semantics.
fn zero_like(bound: &Value) -> Option<Value> {
    Some(match bound {
        Value::Integer(_) | Value::BigInteger(_) => Value::Integer(0),
        Value::Decimal(_) => Value::Decimal(Decimal::ZERO),
        Value::Boolean(_) => Value::Boolean(false),
        Value::Text(_) => Value::Text(String::new()),
        Value::Code(_) => Value::Code(String::new()),
        Value::Date(_) => Value::Date(0),
        Value::Time(_) | Value::UndefinedTime => Value::UndefinedTime,
        Value::DateTime(_) => Value::DateTime(0),
        Value::Duration(_) => Value::Duration(0),
        Value::Char(_) => Value::Char('\0'),
        // An option or enum cell holds an ordinal, and BC zero-initialises it,
        // so an unset cell is the bound's own type at ordinal 0.
        Value::Option {
            type_name, member, ..
        } => Value::Option {
            type_name: type_name.clone(),
            member: member.clone(),
            ordinal: 0,
        },
        _ => return None,
    })
}

/// The current-key fields that determine iteration order.
/// Defaults to the primary key fields.
#[derive(Debug, Clone, Default)]
struct SortKey {
    /// Field numbers, in priority order.
    fields: Vec<FieldNo>,
    /// `Ascending(false)`: iterate the whole key, primary key included, in
    /// reverse.
    descending: bool,
}

impl SortKey {
    fn from_fields(fields: Vec<FieldNo>) -> Self {
        SortKey {
            fields,
            descending: false,
        }
    }

    /// The sort key normalises each cell exactly as the primary-key index does. A BC
    /// `Code` cell is caseless, so `'a'` must sort next to `'A'` rather than after every
    /// upper-case value, and an `Integer` cell must sort among `Decimal` cells by value
    /// rather than ahead of them all on `Value`'s variant tag. A cell the row never
    /// assigned sorts as the field's typed default, as BC stores it (checks-A5.md
    /// round 3, C1).
    fn key_of(&self, row: &Row, defaults: &HashMap<FieldNo, Value>) -> Vec<Value> {
        self.fields
            .iter()
            .map(|f| {
                cell_or_default(row, defaults, *f)
                    .map(normalize_key_value)
                    .unwrap_or(Value::Empty)
            })
            .collect()
    }
}

thread_local! {
    /// Counts the row writes of every table on this thread. A FlowField filter
    /// can read other tables, so `Next` compares this count, not a per-table
    /// one. A run keeps its tables on the one interpreter thread.
    static ROW_WRITES: Cell<u64> = const { Cell::new(0) };
}

/// The number of row writes made on this thread so far.
fn row_writes() -> u64 {
    ROW_WRITES.with(Cell::get)
}

/// Count one row write. Every change to `MockRecord::rows` calls this or
/// [`note_modify`].
fn note_row_write() {
    log_write(None);
}

/// Count a Modify of one row of table `table_id` that changed `fields`.
fn note_modify(table_id: i32, fields: Vec<FieldNo>) {
    log_write(Some(ModifyWrite { table_id, fields }));
}

fn log_write(modify: Option<ModifyWrite>) {
    let number = ROW_WRITES.with(|count| {
        count.set(count.get() + 1);
        count.get()
    });
    WRITE_LOG.with(|log| {
        let mut log = log.borrow_mut();
        if log.len() == WRITE_LOG_CAP {
            log.pop_front();
        }
        log.push_back((number, modify));
    });
}

/// How many of the latest row writes [`WRITE_LOG`] keeps. A loop with one
/// Modify per `Next` needs one entry, so a few dozen covers loops that write
/// several rows per pass.
const WRITE_LOG_CAP: usize = 64;

/// A Modify in the write log: the table and the fields whose value changed.
struct ModifyWrite {
    table_id: i32,
    fields: Vec<FieldNo>,
}

thread_local! {
    /// The latest row writes on this thread with their [`row_writes`] number,
    /// oldest first. `None` is any write other than a Modify.
    static WRITE_LOG: RefCell<VecDeque<(u64, Option<ModifyWrite>)>> =
        const { RefCell::new(VecDeque::new()) };
}

#[cfg(test)]
thread_local! {
    /// How many times `build_iter_set` ran on this thread.
    static ITER_SET_BUILDS: Cell<u64> = const { Cell::new(0) };
}

/// Per-record-variable state over a shared physical table: the row buffer,
/// xRec snapshot, active filters, sort key, and iteration cursor.
///
/// BC gives every record *variable* of a table its own filter set, cursor,
/// and buffer while all variables read/write one physical table. The
/// interpreter therefore keeps one [`MockRecord`] per table (the rows) and
/// one `RecordView` per record variable.
#[derive(Debug, Clone, Default)]
pub struct RecordView {
    /// The current row's field values (the "buffer").
    current: Row,
    /// Snapshot of `current` before the last Modify/Rename (xRec).
    x_rec: Row,
    filters: BTreeMap<FieldNo, FieldFilter>,
    marks: BTreeSet<PrimaryKey>,
    marked_only: bool,
    sort_key: SortKey,
    /// Filtered, sorted keys ready for iteration (built by FindFirst/FindSet).
    iter_set: Vec<PrimaryKey>,
    iter_pos: Option<usize>,
    /// The [`row_writes`] count when `iter_set` was built or last checked.
    /// `Next` walks the snapshot while the writes since leave it as it was
    /// (`MockRecord::snapshot_holds`).
    iter_writes: u64,
    /// FlowFields calculated on this view by `CalcFields`. A FlowField outside
    /// this set reads as its type default (zero), as in BC before a calculation.
    calculated: BTreeSet<FieldNo>,
    /// The value of each filtered FlowField for every stored row, which the
    /// filters test in place of the stored cell. `None` when no filter is on a
    /// FlowField.
    flow_filter_values: Option<FlowFilterValues>,
}

impl RecordView {
    /// Record that `CalcFields` has calculated `field` on this view.
    pub fn mark_calculated(&mut self, field: FieldNo) {
        self.calculated.insert(field);
    }

    /// Whether `CalcFields` has calculated `field` since the buffer was last loaded.
    pub fn is_calculated(&self, field: FieldNo) -> bool {
        self.calculated.contains(&field)
    }

    /// Copy another view's row buffer, `xRec` snapshot and calculated FlowFields
    /// into this view, leaving filters, sort key and cursor untouched.
    ///
    /// This is the by-value record parameter rule: BC hands the callee a
    /// *copy* of the caller's buffer (so unsaved field assignments made before
    /// the call are visible inside the procedure) while the filters and
    /// iteration cursor start fresh and independent of the caller's.
    pub fn copy_buffers_from(&mut self, other: &RecordView) {
        self.current = other.current.clone();
        self.x_rec = other.x_rec.clone();
        self.calculated = other.calculated.clone();
    }

    /// TransferFields changes the buffer but leaves xRec and filters alone.
    /// Only declared fields live here. BC timestamps and system fields are not modelled.
    pub(crate) fn transfer_fields_from(&mut self, other: &RecordView, preserve: &[FieldNo]) {
        // A missing cell means the field default, so an overlay alone would
        // leave stale destination values or fill an unset destination key.
        self.current.retain(|field, _| preserve.contains(field));
        for (field, value) in &other.current {
            if !preserve.contains(field) {
                self.current.insert(*field, value.clone());
            }
        }
        self.calculated.clear();
        self.iter_pos = None;
    }

    /// The fields of this view's filters, in field number order.
    pub fn filtered_fields(&self) -> impl Iterator<Item = FieldNo> + '_ {
        self.filters.keys().copied()
    }

    /// Set the values the filters on the FlowFields `fields` test: for each
    /// stored row key, the value of each field calculated for that row.
    /// Business Central filters a FlowField on the value calculated per row,
    /// on normal and temporary records alike (checks-A5.md round 3, C2).
    pub fn set_flow_filter_values(
        &mut self,
        fields: BTreeSet<FieldNo>,
        by_key: BTreeMap<PrimaryKey, Row>,
    ) {
        self.flow_filter_values = Some(FlowFilterValues { fields, by_key });
    }

    /// Drop the values of [`Self::set_flow_filter_values`].
    pub fn clear_flow_filter_values(&mut self) {
        self.flow_filter_values = None;
    }

    /// Drop the iteration set and position, as `DeleteAll` does.
    pub fn clear_cursor(&mut self) {
        self.iter_set.clear();
        self.iter_pos = None;
    }
}

/// A rename between [`MockRecord::start_rename_in`] and its finish or
/// cancel: the key the row is stored under and the buffer as it was.
#[derive(Debug)]
pub struct PendingRename {
    old_key: PrimaryKey,
    saved: Row,
}

/// Normalize one primary-key component so key lookup follows BC field
/// semantics: `Code` keys are caseless (uppercased) and the Integer/Decimal
/// numeric class unifies (an `Integer` key value matches a stored `Decimal`
/// one). Everything else keys by its exact value.
fn normalize_key_value(value: &Value) -> Value {
    match value {
        Value::Code(s) => Value::Code(s.to_uppercase()),
        Value::Integer(n) | Value::BigInteger(n) => Value::Decimal(Decimal::from(*n)),
        other => other.clone(),
    }
}

fn normalize_key(key: &[Value]) -> PrimaryKey {
    key.iter().map(normalize_key_value).collect()
}

/// Sum numeric cells: Integer when every one is, Decimal otherwise.
fn sum_cells<'a>(cells: impl Iterator<Item = &'a Value>) -> Result<Value, RecordError> {
    let mut int_sum: i64 = 0;
    let mut dec_sum = Decimal::ZERO;
    let mut any_decimal = false;
    for cell in cells {
        match cell {
            Value::Integer(n) | Value::BigInteger(n) => {
                int_sum = int_sum
                    .checked_add(*n)
                    .ok_or(RecordError::FlowArithmeticOverflow("Sum"))?;
                dec_sum = dec_sum
                    .checked_add(Decimal::from(*n))
                    .ok_or(RecordError::FlowArithmeticOverflow("Sum"))?;
            }
            Value::Decimal(d) => {
                any_decimal = true;
                dec_sum = dec_sum
                    .checked_add(*d)
                    .ok_or(RecordError::FlowArithmeticOverflow("Sum"))?;
            }
            _ => {}
        }
    }
    Ok(if any_decimal {
        Value::Decimal(dec_sum)
    } else {
        Value::Integer(int_sum)
    })
}

/// Whether the stored row `key` passes the filters of `view`. A filter on a
/// FlowField reads the value calculated for that row (see
/// [`RecordView::set_flow_filter_values`]), not the stored cell.
fn row_matches_filters(view: &RecordView, key: &PrimaryKey, row: &Row) -> bool {
    if view.marked_only && !view.marks.contains(key) {
        return false;
    }
    for (&field, filter) in &view.filters {
        let value = match &view.flow_filter_values {
            Some(flow) if flow.fields.contains(&field) => {
                flow.by_key.get(key).and_then(|values| values.get(&field))
            }
            _ => row.get(&field),
        };
        if !filter.matches(value.unwrap_or(&Value::Empty)) {
            return false;
        }
    }
    true
}

/// The FlowField values a view's filters test, calculated per stored row.
#[derive(Debug, Clone, Default)]
struct FlowFilterValues {
    fields: BTreeSet<FieldNo>,
    by_key: BTreeMap<PrimaryKey, Row>,
}

/// An in-memory BC record table.
///
/// Supports the standard BC Record API: Init, Get, Insert, Modify, Delete,
/// Rename, FindFirst/FindLast/FindSet/Find, Next, SetRange, SetFilter,
/// IsEmpty, Count, DeleteAll.
///
/// Rows are the shared physical table. View state (buffer/filters/cursor)
/// lives in a [`RecordView`]: the `*_in` methods take an explicit view (one
/// per record variable), and the plain methods delegate to a built-in default
/// view for single-variable callers and unit tests.
#[derive(Debug, Clone)]
pub struct MockRecord {
    pub table_id: i32,
    pub table_name: String,
    primary_key_fields: Vec<FieldNo>,
    rows: BTreeMap<PrimaryKey, Row>,
    /// Field number → the declared type's zero value. Used where BC reads a
    /// field that was never assigned, notably the primary key of a row
    /// inserted straight after `Init`.
    field_defaults: HashMap<FieldNo, Value>,
    /// Field number → the field's evaluated `InitValue`. `init_in` writes
    /// these over the type defaults, except on primary-key fields.
    field_init_values: HashMap<FieldNo, Value>,
    /// Built-in view backing the plain (view-less) API.
    view: RecordView,
}

impl MockRecord {
    pub fn new(
        table_id: i32,
        table_name: impl Into<String>,
        primary_key_fields: Vec<FieldNo>,
    ) -> Self {
        let table_name = table_name.into();
        let sort_key = SortKey::from_fields(primary_key_fields.clone());
        MockRecord {
            table_id,
            table_name,
            primary_key_fields: primary_key_fields.clone(),
            rows: BTreeMap::new(),
            field_defaults: HashMap::new(),
            field_init_values: HashMap::new(),
            view: RecordView {
                sort_key,
                ..RecordView::default()
            },
        }
    }

    /// Replace this table's rows with a copy of the rows in `saved`. `asserterror`
    /// uses it to undo the writes its statement made.
    pub fn restore_rows_from(&mut self, saved: &MockRecord) {
        note_row_write();
        self.rows.clone_from(&saved.rows);
    }

    /// Remove every row from this table.
    pub fn clear_rows(&mut self) {
        note_row_write();
        self.rows.clear();
    }

    /// Attach the table's per-field zero values, recovered from the workspace
    /// table definition.
    pub fn with_field_defaults(mut self, field_defaults: HashMap<FieldNo, Value>) -> Self {
        self.field_defaults = field_defaults;
        self
    }

    /// Attach the evaluated `InitValue` of each field that declares one.
    pub fn with_field_init_values(mut self, field_init_values: HashMap<FieldNo, Value>) -> Self {
        self.field_init_values = field_init_values;
        self
    }

    /// A fresh, unfiltered view of this table sorted by the primary key —
    /// the state a newly declared record variable starts with.
    pub fn new_view(&self) -> RecordView {
        RecordView {
            sort_key: SortKey::from_fields(self.primary_key_fields.clone()),
            ..RecordView::default()
        }
    }

    /// Run `f` against the built-in default view. Temporarily takes the view
    /// out of `self` so `f` can borrow the table and the view disjointly.
    fn with_default_view<R>(&mut self, f: impl FnOnce(&mut Self, &mut RecordView) -> R) -> R {
        let mut view = std::mem::take(&mut self.view);
        let result = f(self, &mut view);
        self.view = view;
        result
    }

    // Several `*_in` methods below take `&self` without touching it: they
    // only mutate the caller's view, but keep the uniform
    // `table.op_in(view, …)` receiver shape shared by every view operation.
    pub fn field_set_in(&self, view: &mut RecordView, field: FieldNo, value: Value) {
        view.current.insert(field, value);
    }

    pub fn field_set(&mut self, field: FieldNo, value: Value) {
        self.view.current.insert(field, value);
    }

    pub fn field_get_in<'a>(&self, view: &'a RecordView, field: FieldNo) -> Option<&'a Value> {
        view.current.get(&field)
    }

    pub fn field_get(&self, field: FieldNo) -> Option<&Value> {
        self.view.current.get(&field)
    }

    pub fn primary_key_len(&self) -> usize {
        self.primary_key_fields.len()
    }

    /// The primary-key field numbers, in key order.
    pub fn primary_key_fields(&self) -> &[FieldNo] {
        &self.primary_key_fields
    }

    /// The current buffer's primary key.
    ///
    /// A key field with no value in the buffer falls back to the field's
    /// declared zero: BC inserts a row under the blank key rather than
    /// refusing, and only rejects a second such insert as a duplicate. The
    /// error remains for a table whose zero values could not be recovered.
    fn current_primary_key(&self, view: &RecordView) -> Result<PrimaryKey, RecordError> {
        self.key_of_row(&view.current)
    }

    /// `INIT` — reset non-key fields to defaults, but PRESERVE primary-key
    /// fields. BC's `Init` keeps the key so the ubiquitous idiom
    /// `Rec."No." := X; Rec.Init(); Rec.Insert();` inserts under `X`; clearing
    /// the whole buffer here loses the key and fails the insert.
    pub fn init_in(&self, view: &mut RecordView) {
        let preserved: Vec<(FieldNo, Value)> = self
            .primary_key_fields
            .iter()
            .filter_map(|f| view.current.get(f).map(|v| (*f, v.clone())))
            .collect();
        view.current.clear();
        view.x_rec.clear();
        view.calculated.clear();
        view.iter_pos = None;
        for (f, v) in &self.field_init_values {
            if !self.primary_key_fields.contains(f) {
                view.current.insert(*f, v.clone());
            }
        }
        for (f, v) in preserved {
            view.current.insert(f, v);
        }
    }

    pub fn init(&mut self) {
        self.with_default_view(|table, view| table.init_in(view));
    }

    /// `RESET` — clear all filters and the sort key; reset to primary key order.
    pub fn reset_in(&self, view: &mut RecordView) {
        view.filters.clear();
        view.marks.clear();
        view.marked_only = false;
        view.sort_key = SortKey::from_fields(self.primary_key_fields.clone());
        view.iter_set.clear();
        view.iter_pos = None;
    }

    pub fn reset(&mut self) {
        self.with_default_view(|table, view| table.reset_in(view));
    }

    /// `GET(key_parts…)` — look up a row by primary key; load into buffer.
    /// Load the stored row with the view's current primary key into the view,
    /// if the table holds one; otherwise leave the view as it is. This is
    /// `xRec` for Modify, Delete and Rename: the row as the table has it.
    pub fn reload_stored_in(&self, view: &mut RecordView) {
        if let Ok(key) = self.current_primary_key(view) {
            if let Some(row) = self.rows.get(&normalize_key(&key)) {
                view.current = row.clone();
                view.x_rec = row.clone();
                view.calculated.clear();
            }
        }
    }

    /// `GET`: load the row with primary key `key`. The cursor of an earlier
    /// Find is dropped, so the next `Next` steps from this row (checks-A5.md
    /// round 3, C3b).
    pub fn get_in(&self, view: &mut RecordView, key: PrimaryKey) -> Result<(), RecordError> {
        let key = normalize_key(&key);
        let row = self.rows.get(&key).ok_or(RecordError::NotFound)?;
        view.current = row.clone();
        view.x_rec = row.clone();
        view.calculated.clear();
        view.clear_cursor();
        Ok(())
    }

    pub fn get(&mut self, key: PrimaryKey) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.get_in(view, key))
    }

    /// The full key for a `Get` given `values` for the leading key fields.
    /// Each trailing key field left out takes its declared default, as BC
    /// fills it, so the lookup still needs an exact match. Returns the first
    /// left-out field that has no declared default as the error.
    pub fn key_with_defaults(&self, mut values: Vec<Value>) -> Result<PrimaryKey, FieldNo> {
        for &field in self.primary_key_fields.get(values.len()..).unwrap_or(&[]) {
            let default = self.field_defaults.get(&field).ok_or(field)?;
            values.push(default.clone());
        }
        Ok(values)
    }

    /// `INSERT`, insert the current buffer as a new row.
    ///
    /// The local store cannot execute table triggers. A caller that explicitly
    /// requests trigger execution must be routed to live Business Central.
    pub fn insert_in(
        &mut self,
        view: &mut RecordView,
        run_trigger: bool,
    ) -> Result<(), RecordError> {
        if run_trigger {
            return Err(RecordError::TriggerExecutionUnsupported("Insert"));
        }
        let key = self.current_primary_key(view)?;
        if self.rows.contains_key(&key) {
            return Err(RecordError::DuplicateKey);
        }
        note_row_write();
        self.rows.insert(key, view.current.clone());
        // BC behaviour: after Insert, xRec mirrors the inserted row (Rec).
        view.x_rec = view.current.clone();
        Ok(())
    }

    pub fn insert(&mut self, run_trigger: bool) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.insert_in(view, run_trigger))
    }

    /// `MODIFY` — overwrite the existing row with the current buffer.
    ///
    /// Saves the prior row as `xRec`.
    pub fn modify_in(
        &mut self,
        view: &mut RecordView,
        run_trigger: bool,
    ) -> Result<(), RecordError> {
        if run_trigger {
            return Err(RecordError::TriggerExecutionUnsupported("Modify"));
        }
        let key = self.current_primary_key(view)?;
        let old_row = self.rows.get_mut(&key).ok_or(RecordError::NotFound)?;
        let changed = old_row
            .keys()
            .chain(view.current.keys())
            .copied()
            .collect::<BTreeSet<FieldNo>>()
            .into_iter()
            .filter(|field| old_row.get(field) != view.current.get(field))
            .collect();
        note_modify(self.table_id, changed);
        view.x_rec = old_row.clone();
        *old_row = view.current.clone();
        Ok(())
    }

    pub fn modify(&mut self, run_trigger: bool) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.modify_in(view, run_trigger))
    }

    /// `DELETE` — remove the row matching the current buffer's primary key.
    pub fn delete_in(
        &mut self,
        view: &mut RecordView,
        run_trigger: bool,
    ) -> Result<(), RecordError> {
        if run_trigger {
            return Err(RecordError::TriggerExecutionUnsupported("Delete"));
        }
        let key = self.current_primary_key(view)?;
        self.rows.remove(&key).ok_or(RecordError::NotFound)?;
        note_row_write();
        // Keep the buffer: in `if FindSet then repeat Delete until Next() = 0`
        // the buffer still holds the deleted row's key, so `next_in` steps
        // from that key's place to the next stored row.
        Ok(())
    }

    pub fn delete(&mut self, run_trigger: bool) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.delete_in(view, run_trigger))
    }

    /// `DELETEALL` — remove every row matching the view's filters.
    ///
    /// Collects the matching keys once and removes them directly, so deleting
    /// n rows costs one pass over the table instead of the O(n² log n)
    /// find-first-then-delete loop. Returns the number of rows removed.
    ///
    /// **Cross-view iteration asymmetry (deliberate).** Unlike
    /// [`Self::delete_in`], which preserves `iter_pos` so BC's canonical
    /// `if FindSet then repeat Delete until Next() = 0` loop keeps stepping,
    /// `DeleteAll` clears *this* view's `iter_set`/`iter_pos`, as the whole set
    /// is gone. Another record variable iterating the table steps from its
    /// buffer over the rows still stored, as after `delete_in`.
    pub fn delete_all_in(
        &mut self,
        view: &mut RecordView,
        run_trigger: bool,
    ) -> Result<usize, RecordError> {
        if run_trigger {
            return Err(RecordError::TriggerExecutionUnsupported("Delete"));
        }
        let doomed: Vec<PrimaryKey> = self
            .rows
            .iter()
            .filter(|(key, row)| row_matches_filters(view, key, row))
            .map(|(key, _)| key.clone())
            .collect();
        note_row_write();
        for key in &doomed {
            self.rows.remove(key);
        }
        view.iter_set.clear();
        view.iter_pos = None;
        Ok(doomed.len())
    }

    pub fn delete_all(&mut self, run_trigger: bool) -> Result<usize, RecordError> {
        self.with_default_view(|table, view| table.delete_all_in(view, run_trigger))
    }

    /// `RENAME(new_key)` — move the current row to a new primary key and
    /// write the buffer to it.
    ///
    /// The new key values must be provided as a `Vec<(FieldNo, Value)>` that
    /// covers all primary key fields. Saves the old row as `xRec`.
    pub fn rename_in(
        &mut self,
        view: &mut RecordView,
        new_key_values: Vec<(FieldNo, Value)>,
    ) -> Result<(), RecordError> {
        let pending = self.start_rename_in(view, new_key_values)?;
        self.finish_rename_in(view, pending)
    }

    /// The first half of `RENAME`: write the new key values into the buffer
    /// and keep the key the row is stored under. Table code that runs before
    /// [`Self::finish_rename_in`] or [`Self::cancel_rename_in`] sees the new
    /// key in the buffer.
    pub fn start_rename_in(
        &self,
        view: &mut RecordView,
        new_key_values: Vec<(FieldNo, Value)>,
    ) -> Result<PendingRename, RecordError> {
        let old_key = self.current_primary_key(view)?;
        let saved = view.current.clone();
        for (field, value) in new_key_values {
            view.current.insert(field, value);
        }
        Ok(PendingRename { old_key, saved })
    }

    /// The second half of `RENAME`: move the stored row to the key the buffer
    /// holds and write the buffer to it, as `MODIFY` does. BC leaves Rec (and
    /// the table) unchanged when Rename fails, so on error the buffer is
    /// restored and the table is not touched. Otherwise the buffer would keep
    /// the new key while the table still holds the old one, and a later
    /// Modify would target a row that does not exist.
    pub fn finish_rename_in(
        &mut self,
        view: &mut RecordView,
        pending: PendingRename,
    ) -> Result<(), RecordError> {
        let moved = self.move_renamed_row(view, &pending.old_key);
        if moved.is_err() {
            view.current = pending.saved;
        }
        moved
    }

    /// Undo [`Self::start_rename_in`]: the buffer gets its old values back.
    pub fn cancel_rename_in(&self, view: &mut RecordView, pending: PendingRename) {
        view.current = pending.saved;
    }

    fn move_renamed_row(
        &mut self,
        view: &mut RecordView,
        old_key: &PrimaryKey,
    ) -> Result<(), RecordError> {
        let new_key = self.current_primary_key(view)?;
        if !self.rows.contains_key(old_key) {
            return Err(RecordError::NotFound);
        }
        if new_key != *old_key && self.rows.contains_key(&new_key) {
            return Err(RecordError::DuplicateKey);
        }
        note_row_write();
        if let Some(old_row) = self.rows.remove(old_key) {
            view.x_rec = old_row;
        }
        self.rows.insert(new_key, view.current.clone());
        Ok(())
    }

    pub fn rename(&mut self, new_key_values: Vec<(FieldNo, Value)>) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.rename_in(view, new_key_values))
    }

    /// `SETCURRENTKEY(fields…)` — change iteration sort order. The direction
    /// set by `Ascending` is kept.
    pub fn set_current_key_in(&self, view: &mut RecordView, fields: Vec<FieldNo>) {
        view.sort_key.fields = fields;
        view.iter_set.clear();
        view.iter_pos = None;
    }

    /// `ASCENDING(flag)` — iterate the current key forwards or backwards.
    pub fn set_ascending_in(&self, view: &mut RecordView, ascending: bool) {
        view.sort_key.descending = !ascending;
        view.iter_set.clear();
        view.iter_pos = None;
    }

    /// `ASCENDING()` — whether the view iterates forwards.
    pub fn is_ascending_in(&self, view: &RecordView) -> bool {
        !view.sort_key.descending
    }

    pub fn set_current_key(&mut self, fields: Vec<FieldNo>) {
        self.with_default_view(|table, view| table.set_current_key_in(view, fields));
    }

    /// `SETRANGE(field, low, high)` — filter a field to an inclusive value range.
    pub fn set_range_in(&self, view: &mut RecordView, field: FieldNo, low: Value, high: Value) {
        view.filters.insert(field, FieldFilter::Range(low, high));
        view.iter_set.clear();
        view.iter_pos = None;
    }

    /// Each filtered field of the view in field number order, with what its
    /// filter was set from.
    pub fn filter_sources_in(&self, view: &RecordView) -> Vec<(FieldNo, FilterSource)> {
        view.filters
            .iter()
            .map(|(&field, filter)| {
                let source = match filter {
                    FieldFilter::Range(low, high) => FilterSource::Range(low.clone(), high.clone()),
                    FieldFilter::Expr(_, text) => FilterSource::Text(text.clone()),
                };
                (field, source)
            })
            .collect()
    }

    pub fn set_range(&mut self, field: FieldNo, low: Value, high: Value) {
        self.with_default_view(|table, view| table.set_range_in(view, field, low, high));
    }

    /// Marks belong to a variable, like its filters. Get bypasses both.
    pub(crate) fn mark_in(&self, view: &mut RecordView, set: Option<bool>) -> bool {
        let key = self.buffer_key(view);
        if let Some(mark) = set {
            if mark {
                view.marks.insert(key.clone());
            } else {
                view.marks.remove(&key);
            }
            if view.marked_only {
                view.iter_set.clear();
                view.iter_pos = None;
            }
        }
        view.marks.contains(&key)
    }

    pub(crate) fn marked_only_in(&self, view: &mut RecordView, set: Option<bool>) -> bool {
        if let Some(active) = set {
            view.marked_only = active;
            view.iter_set.clear();
            view.iter_pos = None;
        }
        view.marked_only
    }

    /// Remove the active filter for one field.
    pub fn clear_filter_in(&self, view: &mut RecordView, field: FieldNo) {
        view.filters.remove(&field);
        view.iter_set.clear();
        view.iter_pos = None;
    }

    pub fn clear_filter(&mut self, field: FieldNo) {
        self.with_default_view(|table, view| table.clear_filter_in(view, field));
    }

    /// `SETFILTER(field, expr)` — set a BC filter expression on a field.
    pub fn set_filter_in(
        &self,
        view: &mut RecordView,
        field: FieldNo,
        expr: &str,
    ) -> Result<(), RecordError> {
        let parsed =
            filter::parse(expr).map_err(|e| RecordError::FilterParse(field, e.to_string()))?;
        self.set_parsed_filter_in(view, field, parsed, expr.to_string());
        Ok(())
    }

    pub(crate) fn set_parsed_filter_in(
        &self,
        view: &mut RecordView,
        field: FieldNo,
        parsed: filter::FilterExpr,
        display: String,
    ) {
        view.filters
            .insert(field, FieldFilter::Expr(parsed, display));
        view.iter_set.clear();
        view.iter_pos = None;
    }

    pub fn set_filter(&mut self, field: FieldNo, expr: &str) -> Result<(), RecordError> {
        self.with_default_view(|table, view| table.set_filter_in(view, field, expr))
    }

    fn build_iter_set(&self, view: &mut RecordView) {
        #[cfg(test)]
        ITER_SET_BUILDS.with(|count| count.set(count.get() + 1));
        view.iter_set = self.matching_keys_in(view);
        view.iter_writes = row_writes();
    }

    /// Whether the rows and order of the view's last built set still hold.
    ///
    /// True when nothing was written since, and also when every write since
    /// is a Modify of this table that changed no field of the sort key, the
    /// primary key or a filter, and the view has no FlowField filter. Such a
    /// Modify moves no row in or out of the set and changes no row's place.
    /// The write log keeps [`WRITE_LOG_CAP`] writes, so after more than that
    /// the set is rebuilt.
    fn snapshot_holds(&self, view: &RecordView) -> bool {
        let now = row_writes();
        if view.iter_writes == now {
            return true;
        }
        if view.flow_filter_values.is_some() {
            return false;
        }
        WRITE_LOG.with(|log| {
            let log = log.borrow();
            let since: Vec<_> = log
                .iter()
                .filter(|(number, _)| *number > view.iter_writes)
                .collect();
            let all_logged = u64::try_from(since.len()).ok() == Some(now - view.iter_writes);
            all_logged
                && since.iter().all(|(_, write)| {
                    write.as_ref().is_some_and(|modify| {
                        modify.table_id == self.table_id
                            && modify.fields.iter().all(|field| {
                                !view.sort_key.fields.contains(field)
                                    && !self.primary_key_fields.contains(field)
                                    && !view.filters.contains_key(field)
                            })
                    })
                })
        })
    }

    /// The keys of the rows the view's filters select, in the order of its
    /// current key.
    pub fn matching_keys_in(&self, view: &RecordView) -> Vec<PrimaryKey> {
        let mut keys: Vec<PrimaryKey> = self
            .rows
            .iter()
            .filter_map(|(key, row)| {
                if row_matches_filters(view, key, row) {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();

        let sort_key = &view.sort_key;
        keys.sort_by(|a, b| {
            let row_a = self.rows.get(a).unwrap();
            let row_b = self.rows.get(b).unwrap();
            sort_key
                .key_of(row_a, &self.field_defaults)
                .cmp(&sort_key.key_of(row_b, &self.field_defaults))
        });
        // Ties on the current key fall back to primary-key order, which
        // descending order reverses too.
        if sort_key.descending {
            keys.reverse();
        }
        keys
    }

    fn load_row_at(&self, view: &mut RecordView, pos: usize) -> Result<(), RecordError> {
        let key = view.iter_set.get(pos).ok_or(RecordError::EndOfSet)?.clone();
        let row = self.rows.get(&key).ok_or(RecordError::NotFound)?;
        view.current = row.clone();
        view.x_rec = row.clone();
        view.calculated.clear();
        view.iter_pos = Some(pos);
        Ok(())
    }

    /// `FINDFIRST` — position on the first matching record.
    pub fn find_first_in(&self, view: &mut RecordView) -> Result<bool, RecordError> {
        self.build_iter_set(view);
        if view.iter_set.is_empty() {
            view.iter_pos = None;
            return Ok(false);
        }
        self.load_row_at(view, 0)?;
        Ok(true)
    }

    pub fn find_first(&mut self) -> Result<bool, RecordError> {
        self.with_default_view(|table, view| table.find_first_in(view))
    }

    /// `FINDLAST` — position on the last matching record.
    pub fn find_last_in(&self, view: &mut RecordView) -> Result<bool, RecordError> {
        self.build_iter_set(view);
        let last = view.iter_set.len().saturating_sub(1);
        if view.iter_set.is_empty() {
            view.iter_pos = None;
            return Ok(false);
        }
        self.load_row_at(view, last)?;
        Ok(true)
    }

    pub fn find_last(&mut self) -> Result<bool, RecordError> {
        self.with_default_view(|table, view| table.find_last_in(view))
    }

    /// `FINDSET` — prepare iteration set and position at first record.
    ///
    /// Returns `false` if the set is empty (no rows match filters).
    pub fn find_set_in(&self, view: &mut RecordView) -> Result<bool, RecordError> {
        self.find_first_in(view)
    }

    pub fn find_set(&mut self) -> Result<bool, RecordError> {
        self.with_default_view(|table, view| table.find_set_in(view))
    }

    /// `FIND(which)`. `-` and `+` stand alone and act as FindFirst and FindLast.
    /// Otherwise `which` holds each of `=`, `>` and `<` at most once, and the
    /// characters are tried in the order written until one finds a record:
    /// `=` the row with the buffer's primary key, `>` the next row and `<` the
    /// previous row in the view's order, measured from the buffer's position.
    /// The buffer row does not need to exist or pass the filters. A miss leaves
    /// the buffer as it was. Checked against Business Central 29 on 2026-11-28.
    pub fn find_in(&self, view: &mut RecordView, which: &str) -> Result<bool, RecordError> {
        match which {
            "-" => return self.find_first_in(view),
            "+" => return self.find_last_in(view),
            _ => {}
        }
        let mut seen = BTreeSet::new();
        let valid = !which.is_empty()
            && which
                .chars()
                .all(|c| matches!(c, '=' | '<' | '>') && seen.insert(c));
        if !valid {
            return Err(RecordError::InvalidFindDirection(which.to_string()));
        }
        self.build_iter_set(view);
        let buffer_key = self.current_primary_key(view)?;
        for c in which.chars() {
            let order = |key: &PrimaryKey| self.order_against_buffer(view, &buffer_key, key);
            let found = match c {
                '=' => view.iter_set.iter().position(|key| *key == buffer_key),
                '>' => view
                    .iter_set
                    .iter()
                    .position(|key| order(key) == std::cmp::Ordering::Greater),
                _ => view
                    .iter_set
                    .iter()
                    .rposition(|key| order(key) == std::cmp::Ordering::Less),
            };
            if let Some(pos) = found {
                self.load_row_at(view, pos)?;
                return Ok(true);
            }
        }
        view.iter_pos = None;
        Ok(false)
    }

    /// Where the stored row `key` stands against the buffer of `view`, whose
    /// primary key is `buffer_key`, in the view's order.
    fn order_against_buffer(
        &self,
        view: &RecordView,
        buffer_key: &PrimaryKey,
        key: &PrimaryKey,
    ) -> std::cmp::Ordering {
        let row = self.rows.get(key).expect("iter_set holds stored keys");
        let ordering = (view.sort_key.key_of(row, &self.field_defaults), key).cmp(&(
            view.sort_key.key_of(&view.current, &self.field_defaults),
            buffer_key,
        ));
        if view.sort_key.descending {
            ordering.reverse()
        } else {
            ordering
        }
    }

    pub fn find(&mut self, which: &str) -> Result<bool, RecordError> {
        self.with_default_view(|table, view| table.find_in(view, which))
    }

    /// The primary key the buffer holds, with unassigned fields read as their
    /// type default.
    fn buffer_key(&self, view: &RecordView) -> PrimaryKey {
        self.primary_key_fields
            .iter()
            .map(|&f| {
                cell_or_default(&view.current, &self.field_defaults, f)
                    .map(normalize_key_value)
                    .unwrap_or(Value::Empty)
            })
            .collect()
    }

    /// Whether `Next` can walk the snapshot the last Find or Next built: the
    /// buffer is still the row it loaded and no row was written since. The
    /// FlowField filter values then need no refresh before the step.
    pub fn next_walks_snapshot(&self, view: &RecordView) -> bool {
        self.snapshot_holds(view) && self.on_cursor(view, &self.buffer_key(view))
    }

    fn on_cursor(&self, view: &RecordView, buffer_key: &PrimaryKey) -> bool {
        view.iter_pos
            .is_some_and(|pos| view.iter_set.get(pos) == Some(buffer_key))
    }

    /// `NEXT(steps)`: move `steps` rows forward (or back for a negative count)
    /// in the view's order and return the number of rows actually moved.
    ///
    /// BC moves as far as it can toward the target, so a `Next(N)` that
    /// overshoots the end stops at the last row and reports the partial move.
    /// A move of 0 leaves the buffer as it was.
    ///
    /// Next steps from the buffer's place in the view's current
    /// key over the rows the filters select now, so a row another variable
    /// moves out of the filters is skipped and a row inserted after the
    /// current place is visited (checks-A5.md round 4, D4). After a Modify of
    /// a key field the step starts from the row's new place (D5). After a
    /// `Get`, or any other change of the buffer's key, the buffer row may lie
    /// outside the filters (round 3, C3, C3b), and a row deleted since is
    /// stepped over (C4). While nothing was written since the last Find or
    /// Next, or only Modifies that leave the set as it was (`snapshot_holds`),
    /// that step walks the snapshot it built, which gives the same rows.
    pub fn next_in(&self, view: &mut RecordView, steps: i32) -> Result<i32, RecordError> {
        if steps == 0 {
            return Ok(0);
        }
        let buffer_key = self.buffer_key(view);
        let forward = steps > 0;
        let wanted = steps.unsigned_abs() as usize;
        let on_cursor = self.snapshot_holds(view) && self.on_cursor(view, &buffer_key);
        if on_cursor {
            // The writes since were checked, so the next check starts here.
            view.iter_writes = row_writes();
        }

        // The positions in `iter_set` Next may land on, nearest first.
        let candidates: Vec<usize> = if on_cursor {
            let pos = view.iter_pos.expect("on_cursor checked iter_pos");
            if forward {
                (pos + 1..view.iter_set.len()).take(wanted).collect()
            } else {
                (0..pos).rev().take(wanted).collect()
            }
        } else {
            self.build_iter_set(view);
            view.iter_pos = None;
            let order =
                |i: &usize| self.order_against_buffer(view, &buffer_key, &view.iter_set[*i]);
            if forward {
                (0..view.iter_set.len())
                    .filter(|i| order(i) == std::cmp::Ordering::Greater)
                    .take(wanted)
                    .collect()
            } else {
                (0..view.iter_set.len())
                    .rev()
                    .filter(|i| order(i) == std::cmp::Ordering::Less)
                    .take(wanted)
                    .collect()
            }
        };
        let Some(&target) = candidates.last() else {
            return Ok(0);
        };
        self.load_row_at(view, target)?;
        let moved = i32::try_from(candidates.len()).expect("at most |steps| candidates");
        Ok(if forward { moved } else { -moved })
    }

    pub fn next(&mut self, steps: i32) -> Result<i32, RecordError> {
        self.with_default_view(|table, view| table.next_in(view, steps))
    }

    /// `ISEMPTY` — `true` if no rows match the view's filters.
    pub fn is_empty_in(&self, view: &RecordView) -> bool {
        self.rows
            .iter()
            .all(|(key, row)| !row_matches_filters(view, key, row))
    }

    pub fn is_empty(&self) -> bool {
        self.is_empty_in(&self.view)
    }

    /// `COUNT` — number of rows matching the view's filters.
    pub fn count_in(&self, view: &RecordView) -> usize {
        self.rows
            .iter()
            .filter(|(key, row)| row_matches_filters(view, key, row))
            .count()
    }

    pub fn count(&self) -> usize {
        self.count_in(&self.view)
    }

    /// `ModifyAll(field, value)` — set `field` on every row the view's
    /// filters select, returning how many changed. A primary-key field would
    /// move rows and is refused.
    pub fn modify_all_in(
        &mut self,
        view: &RecordView,
        field: FieldNo,
        value: Value,
        run_trigger: bool,
    ) -> Result<usize, RecordError> {
        if run_trigger {
            return Err(RecordError::TriggerExecutionUnsupported("ModifyAll"));
        }
        if self.primary_key_fields().contains(&field) {
            return Err(RecordError::PrimaryKeyModifyAll(field));
        }
        note_row_write();
        let mut changed = 0;
        for (key, row) in self.rows.iter_mut() {
            if row_matches_filters(view, key, row) {
                row.insert(field, value.clone());
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Set `field` to `new` in every row where it holds `old`, which is how
    /// a rename reaches the fields that relate to the renamed key. A cell the
    /// row does not hold compares as the field's default. When `field` is
    /// part of the primary key the rows move to their new keys, and a new key
    /// that is already taken fails the whole update. Returns the number of
    /// rows changed.
    pub fn replace_field_value(
        &mut self,
        field: FieldNo,
        old: &Value,
        new: Value,
    ) -> Result<usize, RecordError> {
        let old = normalize_key_value(old);
        let default = self
            .field_defaults
            .get(&field)
            .cloned()
            .unwrap_or(Value::Empty);
        let matching: Vec<PrimaryKey> = self
            .rows
            .iter()
            .filter(|(_, row)| normalize_key_value(row.get(&field).unwrap_or(&default)) == old)
            .map(|(key, _)| key.clone())
            .collect();
        note_row_write();
        if !self.primary_key_fields.contains(&field) {
            for key in &matching {
                if let Some(row) = self.rows.get_mut(key) {
                    row.insert(field, new.clone());
                }
            }
            return Ok(matching.len());
        }
        let mut moved = Vec::with_capacity(matching.len());
        for key in &matching {
            let mut row = self.rows[key].clone();
            row.insert(field, new.clone());
            let new_key = self.key_of_row(&row)?;
            moved.push((key.clone(), new_key, row));
        }
        let vacated: std::collections::BTreeSet<&PrimaryKey> = matching.iter().collect();
        let mut taken = std::collections::BTreeSet::new();
        for (_, new_key, _) in &moved {
            let occupied = self.rows.contains_key(new_key) && !vacated.contains(new_key);
            if occupied || !taken.insert(new_key.clone()) {
                return Err(RecordError::DuplicateKey);
            }
        }
        for (old_key, _, _) in &moved {
            self.rows.remove(old_key);
        }
        for (_, new_key, row) in moved {
            self.rows.insert(new_key, row);
        }
        Ok(matching.len())
    }

    /// The primary key of a stored row, missing cells taken as defaults.
    /// Every stored row with its primary key, in primary key order.
    pub fn stored_rows(&self) -> impl Iterator<Item = (&PrimaryKey, &Row)> {
        self.rows.iter()
    }

    fn key_of_row(&self, row: &Row) -> Result<PrimaryKey, RecordError> {
        self.primary_key_fields
            .iter()
            .map(|&f| {
                row.get(&f)
                    .or_else(|| self.field_defaults.get(&f))
                    .map(normalize_key_value)
                    .ok_or(RecordError::MissingKeyField(f))
            })
            .collect()
    }

    /// `CalcSums` — the total of `field` over the rows the view's filters
    /// select. Integer when every contributing cell is, Decimal otherwise or
    /// when the field is declared Decimal.
    pub fn calc_sum_in(&self, view: &RecordView, field: FieldNo) -> Result<Value, RecordError> {
        let total = sum_cells(
            self.rows
                .iter()
                .filter(|(key, row)| row_matches_filters(view, key, row))
                .filter_map(|(_, row)| row.get(&field)),
        )?;
        let declared_decimal = matches!(self.field_defaults.get(&field), Some(Value::Decimal(_)));
        Ok(match total {
            Value::Integer(n) if declared_decimal => Value::Decimal(Decimal::from(n)),
            other => other,
        })
    }

    pub fn x_rec(&self) -> &Row {
        &self.view.x_rec
    }

    pub fn x_rec_field(&self, field: FieldNo) -> Option<&Value> {
        self.view.x_rec.get(&field)
    }

    /// Evaluate a FlowField `CalcFormula` aggregation over this table's rows.
    ///
    /// This is a **pure read**: it does not touch the current buffer, the active
    /// filters, the sort key or the iteration cursor, so it is safe to run
    /// against a store that another record variable is mid-iteration on (stores
    /// are shared per table name — see `interpreter::records`).
    ///
    /// `conditions` are `(field, filter)` pairs that **all** must match (AND
    /// semantics). `target` is the field being aggregated and is ignored for
    /// `Count`/`Exist`. Numeric aggregates (`Sum`/`Min`/`Max`) return `Integer`
    /// when every contributing cell is an `Integer`, otherwise `Decimal`;
    /// `Average` always returns `Decimal`. An empty match set yields
    /// `Integer(0)` for `Sum`/`Min`/`Max`/`Count`, `Decimal(0)` for `Average`,
    /// `Boolean(false)` for `Exist`, and `Empty` for `Lookup`.
    pub fn calc_flow(
        &self,
        conditions: &[(FieldNo, FlowFilter)],
        target: Option<FieldNo>,
        agg: FlowAgg,
    ) -> Result<Value, RecordError> {
        let defaults = &self.field_defaults;
        let matching: Vec<&Row> = self
            .rows
            .values()
            .filter(|row| {
                conditions.iter().all(|(field, filt)| {
                    flow_filter_matches(
                        filt,
                        cell_or_default(row, defaults, *field).unwrap_or(&Value::Empty),
                    )
                })
            })
            .collect();

        // The cells of the aggregated field across the matching rows.
        let target_cells = || {
            matching
                .iter()
                .filter_map(|row| target.and_then(|t| cell_or_default(row, defaults, t)))
        };

        match agg {
            FlowAgg::Count => Ok(Value::Integer(
                i64::try_from(matching.len())
                    .map_err(|_| RecordError::FlowArithmeticOverflow("Count"))?,
            )),
            FlowAgg::Exist => Ok(Value::Boolean(!matching.is_empty())),
            FlowAgg::Sum => sum_cells(target_cells()),
            FlowAgg::Average => {
                let nums: Vec<Decimal> = target_cells().filter_map(as_number).collect();
                if nums.is_empty() {
                    Ok(Value::Decimal(Decimal::ZERO))
                } else {
                    let sum = nums.iter().copied().try_fold(Decimal::ZERO, |sum, value| {
                        sum.checked_add(value)
                            .ok_or(RecordError::FlowArithmeticOverflow("Average"))
                    })?;
                    let divisor = Decimal::from(nums.len());
                    Ok(Value::Decimal(
                        sum.checked_div(divisor)
                            .ok_or(RecordError::FlowArithmeticOverflow("Average"))?,
                    ))
                }
            }
            FlowAgg::Min | FlowAgg::Max => {
                // Unlike Sum, Min and Max are changed by a row whose cell was
                // never assigned: BC aggregates the field's zero for it, so a
                // set of 5 and unassigned has minimum 0. The substitute is
                // available only when the field's declared zero is known.
                let zero = target.and_then(|t| self.field_defaults.get(&t));
                let mut best: Option<&Value> = None;
                for cell in matching
                    .iter()
                    .filter_map(|row| target.and_then(|t| row.get(&t)).or(zero))
                {
                    let Some(cur) = as_number(cell) else { continue };
                    best = match best {
                        None => Some(cell),
                        Some(prev) => {
                            let prev_n = as_number(prev).unwrap_or(cur);
                            let take = match agg {
                                FlowAgg::Min => cur < prev_n,
                                _ => cur > prev_n,
                            };
                            if take {
                                Some(cell)
                            } else {
                                Some(prev)
                            }
                        }
                    };
                }
                Ok(best.cloned().unwrap_or(Value::Integer(0)))
            }
            FlowAgg::Lookup => Ok(target_cells().next().cloned().unwrap_or(Value::Empty)),
        }
    }
}

/// A row's cell for `field`, or the field's declared zero when the row never
/// assigned it. `Init` keeps only the key, so most rows lack most cells.
fn cell_or_default<'a>(
    row: &'a Row,
    defaults: &'a HashMap<FieldNo, Value>,
    field: FieldNo,
) -> Option<&'a Value> {
    row.get(&field).or_else(|| defaults.get(&field))
}

/// Numeric view of a value for FlowField aggregation (`Integer`/`Decimal`).
fn as_number(v: &Value) -> Option<Decimal> {
    v.as_decimal()
}

/// Test one resolved FlowField condition against a row's cell value.
fn flow_filter_matches(filt: &FlowFilter, cell: &Value) -> bool {
    match filt {
        FlowFilter::Eq(want) => flow_value_eq(want, cell),
        FlowFilter::Expr(expr) => filter::matches(expr, cell),
    }
}

/// Type-tolerant equality used by `FlowFilter::Eq`: exact `Value` equality,
/// else numeric equality, else case-insensitive text equality.
fn flow_value_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (as_number(a), as_number(b)) {
        return x == y;
    }
    match (flow_text(a), flow_text(b)) {
        // Full Unicode folding, matching the rest of the caseless text comparisons.
        (Some(x), Some(y)) => x.to_uppercase() == y.to_uppercase(),
        _ => false,
    }
}

/// Textual view of a value for `flow_value_eq` (`Text`/`Code`/`Option` member,
/// plus a `Boolean` bridge so `WHERE(Flag = CONST(true))` matches a Boolean
/// cell whichever side was parsed as text).
fn flow_text(v: &Value) -> Option<String> {
    match v {
        Value::Text(s) | Value::Code(s) | Value::Guid(s) => Some(s.clone()),
        Value::Option { member, .. } => Some(member.clone()),
        Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn make_table() -> MockRecord {
        MockRecord::new(27, "Item", vec![1])
    }

    /// Helper: build a row with field 1 = no, field 2 = description.
    fn row_simple(no: i64, desc: &str) -> (Row, PrimaryKey) {
        let mut row = BTreeMap::new();
        row.insert(1, Value::Integer(no));
        row.insert(2, Value::Text(desc.to_string()));
        let key = vec![Value::Integer(no)];
        (row, key)
    }

    fn insert_row(rec: &mut MockRecord, no: i64, desc: &str) {
        let (row, _) = row_simple(no, desc);
        for (f, v) in &row {
            rec.field_set(*f, v.clone());
        }
        rec.insert(false).expect("insert should succeed");
    }

    fn insert_code(rec: &mut MockRecord, code: &str) {
        rec.init();
        rec.field_set(1, Value::Code(code.to_string()));
        rec.insert(false).expect("insert should succeed");
    }

    fn iterate_codes(rec: &mut MockRecord) -> Vec<String> {
        let mut out = Vec::new();
        if !rec.find_set().unwrap() {
            return out;
        }
        loop {
            match rec.field_get(1) {
                Some(Value::Code(c)) => out.push(c.clone()),
                other => panic!("key field is {other:?}"),
            }
            if rec.next(1).unwrap() == 0 {
                break;
            }
        }
        out
    }

    /// A `Code` cell is caseless, so `FindSet` must order `'a'` next to `'A'` rather
    /// than after every upper-case value. The primary-key index already folded case;
    /// only the sort key read the raw cell. Found by
    /// `tests/property_record_model.rs::record_operations_match_a_btreemap_model`
    /// with the two inserts below.
    #[test]
    fn find_set_orders_code_keys_caselessly() {
        let mut rec = MockRecord::new(50100, "Prop", vec![1]);
        insert_code(&mut rec, "a");
        insert_code(&mut rec, "AA");
        assert_eq!(iterate_codes(&mut rec), vec!["a", "AA"]);
    }

    /// An `Integer` cell and a `Decimal` cell in the same sort field order by value,
    /// not by `Value`'s variant tag.
    #[test]
    fn find_set_orders_integer_and_decimal_cells_by_value() {
        let mut rec = MockRecord::new(50100, "Prop", vec![1]);
        for v in [
            Value::Decimal(dec!(1.5)),
            Value::Integer(1),
            Value::Integer(2),
        ] {
            rec.init();
            rec.field_set(1, v);
            rec.insert(false).unwrap();
        }
        rec.find_set().unwrap();
        let mut seen = Vec::new();
        loop {
            seen.push(rec.field_get(1).cloned().unwrap());
            if rec.next(1).unwrap() == 0 {
                break;
            }
        }
        assert_eq!(
            seen,
            vec![
                Value::Integer(1),
                Value::Decimal(dec!(1.5)),
                Value::Integer(2)
            ]
        );
    }

    /// The caseless `Code` rule is one rule: the key index folds with full Unicode
    /// uppercase, so `SetRange` must too. Folding only ASCII made
    /// `SetRange('A', 'É')` reject a row filed under `'É'`. Found by the same property
    /// test with `SetRange("A", "É")` followed by `Insert("é")`.
    #[test]
    fn set_range_folds_non_ascii_code_like_the_key_index() {
        let mut rec = MockRecord::new(50100, "Prop", vec![1]);
        insert_code(&mut rec, "é");
        rec.set_range(1, Value::Code("A".into()), Value::Code("É".into()));
        assert_eq!(
            rec.count(),
            1,
            "SetRange must match the row filed under 'É'"
        );
        assert!(!rec.is_empty());
    }

    /// The same rule through `SetFilter`'s ordered comparisons.
    #[test]
    fn set_filter_folds_non_ascii_code_like_the_key_index() {
        let mut rec = MockRecord::new(50100, "Prop", vec![1]);
        insert_code(&mut rec, "é");
        rec.set_filter(1, ">=É").unwrap();
        assert_eq!(rec.count(), 1);
        rec.clear_filter(1);
        rec.set_filter(1, "<=é").unwrap();
        assert_eq!(rec.count(), 1);
    }

    #[test]
    fn test_insert_then_get_matches() {
        let mut rec = make_table();
        insert_row(&mut rec, 1000, "Bike");
        let mut rec2 = rec.clone();
        rec2.get(vec![Value::Integer(1000)]).unwrap();
        assert_eq!(rec2.field_get(2), Some(&Value::Text("Bike".to_string())));
    }

    #[test]
    fn test_delete_then_is_empty() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "X");
        rec.field_set(1, Value::Integer(1));
        rec.delete(false).unwrap();
        assert!(rec.is_empty());
    }

    #[test]
    fn test_modify_xrec_preserved() {
        let mut rec = make_table();
        insert_row(&mut rec, 100, "OriginalName");

        rec.get(vec![Value::Integer(100)]).unwrap();
        let old_desc = rec.field_get(2).cloned().unwrap();
        rec.field_set(2, Value::Text("NewName".to_string()));
        rec.modify(false).unwrap();

        assert_eq!(rec.x_rec_field(2), Some(&old_desc));
        assert_eq!(rec.field_get(2), Some(&Value::Text("NewName".to_string())));
    }

    /// A `Code` field is caseless, so `SetRange("No.", 'ABC')`
    /// must match a stored `'abc'`, and a `Text` filter bound on a `Code` cell
    /// (different `Value` variants) must not fall out via variant-tag ordering.
    #[test]
    fn code_field_setrange_is_caseless() {
        let mut rec = MockRecord::new(50100, "CodeKeyed", vec![1]);
        for code in ["abc", "def", "xyz"] {
            rec.field_set(1, Value::Code(code.to_string()));
            rec.insert(false).expect("insert should succeed");
        }
        rec.set_range(1, Value::Text("ABC".into()), Value::Text("ABC".into()));
        assert_eq!(rec.count(), 1, "SetRange('ABC') must match stored 'abc'");

        rec.reset();
        rec.set_range(1, Value::Code("ABC".into()), Value::Code("DEF".into()));
        assert_eq!(
            rec.count(),
            2,
            "range [ABC..DEF] must match 'abc' and 'def'"
        );

        rec.reset();
        rec.set_range(1, Value::Text("QQQ".into()), Value::Text("QQQ".into()));
        assert_eq!(rec.count(), 0);
    }

    /// A `Text` field is case-sensitive; only `Code` is caseless.
    /// `SetRange('ABC')` on a Text cell must NOT match a stored `'abc'`.
    #[test]
    fn text_field_setrange_is_case_sensitive() {
        let mut rec = MockRecord::new(50101, "TextKeyed", vec![1]);
        for v in ["abc", "ABC", "AbC"] {
            rec.field_set(1, Value::Text(v.to_string()));
            rec.insert(false).expect("insert should succeed");
        }
        rec.set_range(1, Value::Text("ABC".into()), Value::Text("ABC".into()));
        assert_eq!(
            rec.count(),
            1,
            "Text SetRange('ABC') must match only the exact-case 'ABC'"
        );
    }

    /// A numeric field filter tolerates mixed Integer and Decimal bounds;
    /// an Integer cell in [1.5 .. 3.5] matches when the bounds are Decimals.
    #[test]
    fn numeric_field_setrange_mixes_integer_and_decimal() {
        let mut rec = MockRecord::new(50102, "NumKeyed", vec![1]);
        for n in 1..=5i64 {
            rec.field_set(1, Value::Integer(n));
            rec.insert(false).expect("insert should succeed");
        }
        rec.set_range(1, Value::Decimal(dec!(1.5)), Value::Decimal(dec!(3.5)));
        assert_eq!(rec.count(), 2, "integers 2 and 3 fall in [1.5..3.5]");
    }

    #[test]
    fn test_count_after_mass_delete_is_zero() {
        let mut rec = make_table();
        for i in 1..=10i64 {
            insert_row(&mut rec, i, "item");
        }
        assert_eq!(rec.count(), 10);

        for i in 1..=10i64 {
            rec.field_set(1, Value::Integer(i));
            rec.delete(false).unwrap();
        }
        assert_eq!(rec.count(), 0);
        assert!(rec.is_empty());
    }

    #[test]
    fn delete_during_findset_iteration_drains_the_set() {
        let mut rec = make_table();
        for i in 1..=5i64 {
            insert_row(&mut rec, i, "item");
        }
        assert!(rec.find_set().unwrap());
        loop {
            rec.delete(false).expect("delete current row");
            if rec.next(1).expect("next after delete must not error") == 0 {
                break;
            }
        }
        assert_eq!(rec.count(), 0, "delete loop must drain every row");
        assert!(rec.is_empty());
    }

    #[test]
    fn test_findset_iteration_order_matches_sort_key() {
        let mut rec = make_table();
        for i in [5i64, 3, 1, 4, 2] {
            insert_row(&mut rec, i, "x");
        }
        assert!(rec.find_set().unwrap());
        let mut order = vec![rec.field_get(1).unwrap().clone()];
        while rec.next(1).unwrap() != 0 {
            order.push(rec.field_get(1).unwrap().clone());
        }
        let expected: Vec<Value> = (1i64..=5).map(Value::Integer).collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn test_setrange_filters_before_iteration() {
        let mut rec = make_table();
        for i in 1i64..=10 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(3), Value::Integer(7));
        assert!(rec.find_set().unwrap());
        let mut seen = Vec::new();
        seen.push(rec.field_get(1).unwrap().clone());
        while rec.next(1).unwrap() != 0 {
            seen.push(rec.field_get(1).unwrap().clone());
        }
        let expected: Vec<Value> = (3i64..=7).map(Value::Integer).collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn clear_filter_restores_unfiltered_iteration() {
        let mut rec = make_table();
        for i in 1i64..=3 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(2), Value::Integer(2));
        assert_eq!(rec.count(), 1);

        rec.clear_filter(1);

        assert_eq!(rec.count(), 3);
    }

    #[test]
    fn test_set_current_key_changes_iteration_order() {
        let mut rec = MockRecord::new(99, "Test", vec![1]);
        for (no, priority) in [(10i64, 30i64), (20, 10), (30, 20)] {
            rec.field_set(1, Value::Integer(no));
            rec.field_set(3, Value::Integer(priority));
            rec.insert(false).unwrap();
        }
        rec.set_current_key(vec![3]);
        assert!(rec.find_set().unwrap());
        let mut seen_no = Vec::new();
        seen_no.push(rec.field_get(1).unwrap().clone());
        while rec.next(1).unwrap() != 0 {
            seen_no.push(rec.field_get(1).unwrap().clone());
        }
        assert_eq!(
            seen_no,
            vec![Value::Integer(20), Value::Integer(30), Value::Integer(10)]
        );
    }

    #[test]
    fn test_rename_moves_row() {
        let mut rec = make_table();
        insert_row(&mut rec, 100, "Alpha");
        rec.get(vec![Value::Integer(100)]).unwrap();
        rec.rename(vec![(1, Value::Integer(200))]).unwrap();

        assert!(rec.get(vec![Value::Integer(100)]).is_err());
        rec.get(vec![Value::Integer(200)]).unwrap();
        assert_eq!(rec.field_get(2), Some(&Value::Text("Alpha".to_string())));
    }

    #[test]
    fn test_insert_duplicate_key_error() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "A");
        rec.field_set(1, Value::Integer(1));
        rec.field_set(2, Value::Text("B".to_string()));
        let err = rec.insert(false).unwrap_err();
        assert_eq!(err, RecordError::DuplicateKey);
    }

    #[test]
    fn test_get_missing_record_error() {
        let mut rec = make_table();
        let err = rec.get(vec![Value::Integer(999)]).unwrap_err();
        assert_eq!(err, RecordError::NotFound);
    }

    #[test]
    fn test_modify_nonexistent_error() {
        let mut rec = make_table();
        rec.field_set(1, Value::Integer(1));
        let err = rec.modify(false).unwrap_err();
        assert_eq!(err, RecordError::NotFound);
    }

    #[test]
    fn test_delete_nonexistent_error() {
        let mut rec = make_table();
        rec.field_set(1, Value::Integer(1));
        let err = rec.delete(false).unwrap_err();
        assert_eq!(err, RecordError::NotFound);
    }

    #[test]
    fn next_without_a_find_on_an_empty_table_moves_nothing() {
        let mut rec = make_table();
        assert_eq!(rec.next(1).unwrap(), 0);
    }

    #[test]
    fn test_findset_empty_table_returns_false() {
        let mut rec = make_table();
        assert!(!rec.find_set().unwrap());
    }

    #[test]
    fn test_invalid_setfilter_returns_error() {
        let mut rec = make_table();
        assert!(rec.set_filter(1, "").is_err());
    }

    #[test]
    fn test_rename_to_existing_key_error() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "A");
        insert_row(&mut rec, 2, "B");
        rec.get(vec![Value::Integer(1)]).unwrap();
        let err = rec.rename(vec![(1, Value::Integer(2))]).unwrap_err();
        assert_eq!(err, RecordError::DuplicateKey);
    }

    #[test]
    fn failed_rename_leaves_buffer_and_table_in_sync() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "A");
        insert_row(&mut rec, 2, "B");
        rec.get(vec![Value::Integer(1)]).unwrap();
        let err = rec.rename(vec![(1, Value::Integer(2))]).unwrap_err();
        assert_eq!(err, RecordError::DuplicateKey);
        // BC leaves Rec unchanged on a failed Rename: the buffer must still
        // hold the OLD key, not the attempted new one.
        assert_eq!(rec.field_get(1), Some(&Value::Integer(1)));
        // And the buffer/table stay in sync: a subsequent Modify targets the
        // old row and succeeds.
        rec.field_set(2, Value::Text("A2".to_string()));
        rec.modify(false)
            .expect("Modify after a failed Rename must still target the old row");
        rec.get(vec![Value::Integer(1)]).unwrap();
        assert_eq!(rec.field_get(2), Some(&Value::Text("A2".to_string())));
        // The neighbouring row is untouched.
        rec.get(vec![Value::Integer(2)]).unwrap();
        assert_eq!(rec.field_get(2), Some(&Value::Text("B".to_string())));
    }

    #[test]
    fn test_setfilter_bc_expression() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "item");
        }
        rec.set_filter(1, ">=3").unwrap();
        assert_eq!(rec.count(), 3);
    }

    #[test]
    fn test_find_first_and_last() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "x");
        }
        assert!(rec.find_first().unwrap());
        assert_eq!(rec.field_get(1), Some(&Value::Integer(1)));

        assert!(rec.find_last().unwrap());
        assert_eq!(rec.field_get(1), Some(&Value::Integer(5)));
    }

    #[test]
    fn test_find_directions() {
        let mut rec = make_table();
        for i in [10i64, 20, 30] {
            insert_row(&mut rec, i, "x");
        }
        assert!(rec.find("-").unwrap());
        assert_eq!(rec.field_get(1), Some(&Value::Integer(10)));

        assert!(rec.find("+").unwrap());
        assert_eq!(rec.field_get(1), Some(&Value::Integer(30)));
    }

    #[derive(Clone, Copy)]
    enum Setup {
        Asc,
        Desc,
        Filter,
        GapAsc,
        GapDesc,
        Empty,
    }

    /// Each row is a case from the Business Central 29 run on the CDX demo
    /// tenant on 2026-11-28 (review-loop round-02/checks-A5.md, "D2: Find"):
    /// setup, buffer key, Find string, then the return value and the key in the
    /// buffer afterwards, or `None` for a runtime error. Rows 1, 2 and 3 exist,
    /// except after `GapAsc`/`GapDesc` (rows 1 and 3) and `Empty` (no rows).
    /// `Find()` rows use `=`, which the interpreter passes for no argument.
    #[test]
    fn find_follows_business_central_for_every_checked_case() {
        type Case = (Setup, i64, &'static str, Option<(bool, i64)>);
        let cases: &[Case] = &[
            (Setup::Asc, 2, "=", Some((true, 2))),
            (Setup::Asc, 2, ">", Some((true, 3))),
            (Setup::Asc, 2, "<", Some((true, 1))),
            (Setup::Asc, 2, "=><", Some((true, 2))),
            (Setup::Asc, 2, "=<>", Some((true, 2))),
            (Setup::Asc, 2, "<>", Some((true, 1))),
            (Setup::Asc, 2, "><", Some((true, 3))),
            (Setup::Asc, 4, "=><", Some((true, 3))),
            (Setup::Asc, 4, "=>", Some((false, 4))),
            (Setup::Asc, 4, "=<", Some((true, 3))),
            (Setup::Asc, 4, ">", Some((false, 4))),
            (Setup::Asc, 4, "<", Some((true, 3))),
            (Setup::Asc, 0, "=><", Some((true, 1))),
            (Setup::Asc, 0, ">", Some((true, 1))),
            (Setup::Asc, 0, "<", Some((false, 0))),
            (Setup::Asc, 2, ">=", Some((true, 3))),
            (Setup::Asc, 2, "<=", Some((true, 1))),
            (Setup::Asc, 2, ">=<", Some((true, 3))),
            (Setup::Asc, 2, "<=>", Some((true, 1))),
            (Setup::Asc, 2, "><=", Some((true, 3))),
            (Setup::Asc, 2, "<>=", Some((true, 1))),
            (Setup::Asc, 1, "<>", Some((true, 2))),
            (Setup::Asc, 3, "<>", Some((true, 2))),
            (Setup::Asc, 1, "><", Some((true, 2))),
            (Setup::Asc, 3, "><", Some((true, 2))),
            (Setup::Asc, 4, "<>", Some((true, 3))),
            (Setup::Asc, 0, "<>", Some((true, 1))),
            (Setup::Asc, 2, "-", Some((true, 1))),
            (Setup::Asc, 2, "+", Some((true, 3))),
            (Setup::Asc, 2, "=", Some((true, 2))),
            (Setup::Desc, 2, "=", Some((true, 2))),
            (Setup::Desc, 2, ">", Some((true, 1))),
            (Setup::Desc, 2, "<", Some((true, 3))),
            (Setup::Desc, 2, "=><", Some((true, 2))),
            (Setup::Desc, 2, "=<>", Some((true, 2))),
            (Setup::Desc, 2, "<>", Some((true, 3))),
            (Setup::Desc, 2, "><", Some((true, 1))),
            (Setup::Desc, 4, "=><", Some((true, 3))),
            (Setup::Desc, 4, "=>", Some((true, 3))),
            (Setup::Desc, 4, "=<", Some((false, 4))),
            (Setup::Desc, 4, ">", Some((true, 3))),
            (Setup::Desc, 4, "<", Some((false, 4))),
            (Setup::Desc, 0, "=><", Some((true, 1))),
            (Setup::Desc, 0, ">", Some((false, 0))),
            (Setup::Desc, 0, "<", Some((true, 1))),
            (Setup::Desc, 2, ">=", Some((true, 1))),
            (Setup::Desc, 2, "<=", Some((true, 3))),
            (Setup::Desc, 2, ">=<", Some((true, 1))),
            (Setup::Desc, 2, "<=>", Some((true, 3))),
            (Setup::Desc, 2, "><=", Some((true, 1))),
            (Setup::Desc, 2, "<>=", Some((true, 3))),
            (Setup::Desc, 1, "<>", Some((true, 2))),
            (Setup::Desc, 3, "<>", Some((true, 2))),
            (Setup::Desc, 1, "><", Some((true, 2))),
            (Setup::Desc, 3, "><", Some((true, 2))),
            (Setup::Desc, 4, "<>", Some((true, 3))),
            (Setup::Desc, 0, "<>", Some((true, 1))),
            (Setup::Desc, 2, "-", Some((true, 3))),
            (Setup::Desc, 2, "+", Some((true, 1))),
            (Setup::Desc, 2, "=", Some((true, 2))),
            (Setup::Filter, 2, "=", Some((false, 2))),
            (Setup::Filter, 2, "=><", Some((true, 3))),
            (Setup::Asc, 1, "<=>", Some((true, 1))),
            (Setup::Asc, 1, "<>=", Some((true, 2))),
            (Setup::Asc, 1, "<=", Some((true, 1))),
            (Setup::Asc, 3, ">=<", Some((true, 3))),
            (Setup::Asc, 3, "><=", Some((true, 2))),
            (Setup::Asc, 3, ">=", Some((true, 3))),
            (Setup::Asc, 4, "=", Some((false, 4))),
            (Setup::Asc, 4, "=", Some((false, 4))),
            (Setup::GapAsc, 2, "=><", Some((true, 3))),
            (Setup::GapAsc, 2, "=<>", Some((true, 1))),
            (Setup::GapDesc, 2, "=><", Some((true, 1))),
            (Setup::GapDesc, 2, "=<>", Some((true, 3))),
            (Setup::Empty, 2, "=><", Some((false, 2))),
            (Setup::Empty, 2, "-", Some((false, 2))),
            (Setup::Empty, 2, "+", Some((false, 2))),
            (Setup::Empty, 2, "=", Some((false, 2))),
            (Setup::Empty, 2, "", None),
        ];
        for (index, &(setup, key, which, expected)) in cases.iter().enumerate() {
            let mut rec = make_table();
            for i in 1i64..=3 {
                insert_row(&mut rec, i, "x");
            }
            match setup {
                Setup::Asc => {}
                Setup::Desc => rec.with_default_view(|t, v| t.set_ascending_in(v, false)),
                Setup::Filter => rec.set_range(1, Value::Integer(3), Value::Integer(3)),
                Setup::GapAsc | Setup::GapDesc => {
                    rec.get(vec![Value::Integer(2)]).unwrap();
                    rec.delete(false).unwrap();
                    if matches!(setup, Setup::GapDesc) {
                        rec.with_default_view(|t, v| t.set_ascending_in(v, false));
                    }
                }
                Setup::Empty => {
                    rec.delete_all(false).unwrap();
                }
            }
            rec.field_set(1, Value::Integer(key));
            let result = rec.find(which);
            match expected {
                None => assert_eq!(
                    result,
                    Err(RecordError::InvalidFindDirection(which.to_string())),
                    "case {index}"
                ),
                Some((found, after)) => {
                    assert_eq!(
                        result,
                        Ok(found),
                        "case {index}: Find('{which}') at key {key}"
                    );
                    assert_eq!(
                        rec.field_get(1).map(normalize_key_value),
                        Some(normalize_key_value(&Value::Integer(after))),
                        "case {index}: key after Find('{which}') at key {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn find_continues_with_next_from_the_row_it_found() {
        let mut rec = make_table();
        for i in 1i64..=3 {
            insert_row(&mut rec, i, "x");
        }
        rec.field_set(1, Value::Integer(2));
        assert_eq!(rec.find("="), Ok(true));
        assert_eq!(rec.next(1), Ok(1));
        assert_eq!(rec.field_get(1), Some(&Value::Integer(3)));
    }

    #[test]
    fn find_rejects_a_repeated_or_mixed_string() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "x");
        for which in ["==", "<<", "=-", "-+", "+=", "?"] {
            assert_eq!(
                rec.find(which),
                Err(RecordError::InvalidFindDirection(which.to_string())),
                "{which}"
            );
        }
    }

    #[test]
    fn test_composite_primary_key() {
        let mut rec = MockRecord::new(37, "Sales Line", vec![1, 2]);
        rec.field_set(1, Value::Text("Order".to_string()));
        rec.field_set(2, Value::Integer(1000));
        rec.field_set(3, Value::Integer(10)); // line amount
        rec.insert(false).unwrap();

        let key = vec![Value::Text("Order".to_string()), Value::Integer(1000)];
        rec.get(key).unwrap();
        assert_eq!(rec.field_get(3), Some(&Value::Integer(10)));
    }

    #[test]
    fn test_is_empty_respects_filters() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(100), Value::Integer(200));
        assert!(rec.is_empty());
        rec.reset();
        assert!(!rec.is_empty());
    }

    #[test]
    fn marks_are_local_to_the_view_and_reset_removes_them() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "one");
        insert_row(&mut rec, 2, "two");
        let mut v = rec.new_view();
        rec.get_in(&mut v, vec![Value::Integer(1)]).unwrap();
        assert!(!rec.mark_in(&mut v, None));
        assert!(rec.mark_in(&mut v, Some(true)));
        rec.marked_only_in(&mut v, Some(true));
        assert_eq!(rec.count_in(&v), 1);
        assert_eq!(rec.count(), 2);
        rec.get_in(&mut v, vec![Value::Integer(2)]).unwrap();
        assert!(!rec.mark_in(&mut v, None));
        rec.reset_in(&mut v);
        assert!(!rec.marked_only_in(&mut v, None));
        rec.marked_only_in(&mut v, Some(true));
        assert_eq!(rec.count_in(&v), 0);
    }

    #[test]
    fn english_text_range_orders_accents_before_case() {
        let mut rec = make_table();
        for (i, s) in ["F", "é", "f", "E", "e", "Z"].iter().enumerate() {
            insert_row(&mut rec, i as i64, s);
        }
        rec.set_current_key(vec![2]);
        rec.set_range(2, Value::Text("e".into()), Value::Text("f".into()));
        assert!(rec.find_first().unwrap());
        for (expected, step) in [("e", 1), ("E", 1), ("é", 1), ("f", 0)] {
            assert_eq!(rec.field_get(2), Some(&Value::Text(expected.into())));
            assert_eq!(rec.next(1).unwrap(), step);
        }
        rec.set_filter(2, "e..f").unwrap();
        assert_eq!(rec.count(), 4);
    }

    #[test]
    fn test_reset_clears_filters() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(3), Value::Integer(3));
        assert_eq!(rec.count(), 1);
        rec.reset();
        assert_eq!(rec.count(), 5);
    }

    #[test]
    fn decimal_primary_key_equality_is_consistent() {
        let d = Value::Decimal(dec!(1.25));
        assert!(d == d, "Eq contract: a == a must hold for a Decimal value");
        assert_eq!(
            d.cmp(&Value::Decimal(dec!(1.25))),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn decimal_primary_key_round_trips() {
        let mut rec = MockRecord::new(99, "DecTable", vec![1]);
        rec.field_set(1, Value::Decimal(dec!(3.14)));
        rec.field_set(2, Value::Text("decrow".to_string()));
        rec.insert(false).expect("insert Decimal PK should succeed");

        rec.field_set(1, Value::Decimal(dec!(3.14)));
        rec.field_set(2, Value::Text("duplicate".to_string()));
        let err = rec.insert(false).unwrap_err();
        assert_eq!(
            err,
            RecordError::DuplicateKey,
            "Decimal PK must trigger DuplicateKey on second insert"
        );
    }

    #[test]
    fn replace_field_value_rewrites_matching_cells() {
        let mut rec = MockRecord::new(28, "Entry", vec![1]);
        for (no, parent) in [(1, "OLD"), (2, "old"), (3, "OTHER")] {
            rec.init();
            rec.field_set(1, Value::Integer(no));
            rec.field_set(2, Value::Code(parent.to_string()));
            rec.insert(false).unwrap();
        }
        let changed = rec
            .replace_field_value(2, &Value::Code("OLD".into()), Value::Code("NEW".into()))
            .unwrap();
        assert_eq!(changed, 2, "Code compares caselessly");
        rec.get(vec![Value::Integer(2)]).unwrap();
        assert_eq!(rec.field_get(2), Some(&Value::Code("NEW".into())));
        rec.get(vec![Value::Integer(3)]).unwrap();
        assert_eq!(rec.field_get(2), Some(&Value::Code("OTHER".into())));
    }

    #[test]
    fn replace_field_value_moves_rows_whose_key_holds_it() {
        let mut rec = MockRecord::new(29, "Line", vec![1, 2]);
        for (doc, line) in [("OLD", 1), ("OLD", 2), ("NEW", 1)] {
            rec.init();
            rec.field_set(1, Value::Code(doc.to_string()));
            rec.field_set(2, Value::Integer(line));
            rec.insert(false).unwrap();
        }
        let taken =
            rec.replace_field_value(1, &Value::Code("OLD".into()), Value::Code("NEW".into()));
        assert_eq!(taken, Err(RecordError::DuplicateKey));
        assert_eq!(rec.count(), 3, "a failed update leaves the rows alone");
        rec.get(vec![Value::Code("NEW".into()), Value::Integer(1)])
            .unwrap();
        rec.delete(false).unwrap();
        let moved = rec
            .replace_field_value(1, &Value::Code("OLD".into()), Value::Code("NEW".into()))
            .unwrap();
        assert_eq!(moved, 2);
        assert!(rec
            .get(vec![Value::Code("OLD".into()), Value::Integer(1)])
            .is_err());
        rec.get(vec![Value::Code("NEW".into()), Value::Integer(2)])
            .unwrap();
    }

    #[test]
    fn rename_to_same_key_succeeds() {
        let mut rec = make_table();
        insert_row(&mut rec, 42, "SameKey");
        rec.get(vec![Value::Integer(42)]).unwrap();
        rec.rename(vec![(1, Value::Integer(42))]).unwrap();
        rec.get(vec![Value::Integer(42)])
            .expect("row must survive no-op rename to same key");
        assert_eq!(rec.field_get(2), Some(&Value::Text("SameKey".to_string())));
    }

    #[test]
    fn setfilter_overwrites_setrange_on_same_field() {
        let mut rec = make_table();
        for i in 1i64..=10 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(3), Value::Integer(7));
        rec.set_filter(1, ">=5").unwrap();
        let count = rec.count();
        assert_eq!(count, 6, "SetFilter after SetRange on same field must overwrite (last-write-wins), giving >=5 → 6 rows");
    }

    #[test]
    fn setrange_and_setfilter_compose_across_fields() {
        let mut rec = MockRecord::new(99, "Test", vec![1]);
        for i in 1i64..=10 {
            rec.field_set(1, Value::Integer(i));
            let label = if i % 2 == 0 { "A" } else { "B" };
            rec.field_set(2, Value::Text(label.to_string()));
            rec.insert(false).unwrap();
        }
        rec.set_range(1, Value::Integer(3), Value::Integer(7));
        rec.set_filter(2, "A").unwrap();
        assert_eq!(
            rec.count(),
            2,
            "Filters on different fields must be AND: rows 4 and 6"
        );
    }

    #[test]
    fn modify_after_init_preserves_key() {
        let mut rec = make_table();
        insert_row(&mut rec, 1, "Row");
        rec.init(); // resets non-key fields, PRESERVES the key
        assert_eq!(
            rec.field_get(1),
            Some(&Value::Integer(1)),
            "Init must preserve the primary-key field"
        );
        rec.modify(false)
            .expect("Modify after Init should target the preserved key's row");
    }

    #[test]
    fn test_modify_with_no_key_set() {
        let mut rec = make_table();
        let err = rec.modify(false).unwrap_err();
        assert!(
            matches!(err, RecordError::MissingKeyField(_)),
            "Modify with no key set should return MissingKeyField, got: {err:?}"
        );
    }

    #[test]
    fn init_after_key_supports_insert_idiom() {
        let mut rec = make_table();
        rec.field_set(1, Value::Integer(42));
        rec.init();
        rec.insert(false)
            .expect("Insert after Init-with-key must succeed");
        rec.get(vec![Value::Integer(42)]).expect("row 42 exists");
    }

    #[test]
    fn next_clamps_and_reports_actual_steps() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "r");
        }
        rec.find_set().unwrap(); // position at first (pos 0)
        assert_eq!(
            rec.next(10).unwrap(),
            4,
            "Next overshoot reports actual steps"
        );
        assert_eq!(
            rec.field_get(1),
            Some(&Value::Integer(5)),
            "Next overshoot lands on the last row"
        );
        assert_eq!(rec.next(1).unwrap(), 0);
    }

    fn iter_set_builds() -> u64 {
        ITER_SET_BUILDS.with(Cell::get)
    }

    /// 200 rows walked with one Modify of a field outside the key per pass.
    /// The set is built once, by FindSet, and every row is visited once.
    #[test]
    fn a_modify_outside_the_key_and_filters_keeps_the_next_snapshot() {
        let mut rec = make_table();
        for i in 1i64..=200 {
            insert_row(&mut rec, i, "r");
        }
        let before = iter_set_builds();
        assert!(rec.find_set().unwrap());
        let mut visited = Vec::new();
        loop {
            let Some(Value::Integer(no)) = rec.field_get(1).cloned() else {
                panic!("the buffer holds no row number");
            };
            visited.push(no);
            rec.field_set(2, Value::Text(format!("done {no}")));
            rec.modify(false).unwrap();
            if rec.next(1).unwrap() == 0 {
                break;
            }
        }
        assert_eq!(visited, (1..=200).collect::<Vec<i64>>());
        assert_eq!(iter_set_builds() - before, 1, "only FindSet builds the set");
    }

    /// The same loop with a filter on the modified field. The Modify can move
    /// a row out of the filter, so each Next rebuilds the set.
    #[test]
    fn a_modify_of_a_filter_field_rebuilds_the_next_set() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "r");
        }
        rec.set_filter(2, "r|done").unwrap();
        let before = iter_set_builds();
        assert!(rec.find_set().unwrap());
        let mut passes = 0;
        loop {
            passes += 1;
            rec.field_set(2, Value::Text("done".to_string()));
            rec.modify(false).unwrap();
            if rec.next(1).unwrap() == 0 {
                break;
            }
        }
        assert_eq!(passes, 5);
        assert_eq!(iter_set_builds() - before, 1 + 5, "FindSet, then each Next");
    }

    #[test]
    fn modify_after_reset_retains_current_record() {
        let mut rec = make_table();
        insert_row(&mut rec, 10, "Ten");
        rec.get(vec![Value::Integer(10)]).unwrap();
        rec.reset();
        rec.field_set(2, Value::Text("TenModified".to_string()));
        rec.modify(false)
            .expect("Modify after reset should succeed when buffer has valid key");
        rec.get(vec![Value::Integer(10)]).unwrap();
        assert_eq!(
            rec.field_get(2),
            Some(&Value::Text("TenModified".to_string()))
        );
    }

    #[test]
    fn findset_allows_modify_during_iteration() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "original");
        }
        assert!(rec.find_set().unwrap());
        let mut visited = Vec::new();
        loop {
            let key = rec.field_get(1).unwrap().clone();
            visited.push(key.clone());
            rec.field_set(2, Value::Text("modified".to_string()));
            rec.modify(false)
                .expect("modify during iteration must not fail");
            if rec.next(1).unwrap() == 0 {
                break;
            }
        }
        assert_eq!(
            visited.len(),
            5,
            "All 5 rows must be visited during iteration with mid-loop Modify"
        );
        for i in 1i64..=5 {
            rec.get(vec![Value::Integer(i)]).unwrap();
            assert_eq!(
                rec.field_get(2),
                Some(&Value::Text("modified".to_string())),
                "Row {i} should have been modified"
            );
        }
    }

    #[test]
    fn count_and_isempty_reflect_delete_all() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "item");
        }
        assert_eq!(rec.count(), 5);
        assert!(!rec.is_empty());

        for i in 1i64..=5 {
            rec.field_set(1, Value::Integer(i));
            rec.delete(false).unwrap();
        }
        assert_eq!(rec.count(), 0, "Count must be 0 after deleting all rows");
        assert!(
            rec.is_empty(),
            "IsEmpty must be true after deleting all rows"
        );
        assert!(
            !rec.find_set().unwrap(),
            "FindSet on empty table must return false"
        );
    }

    #[test]
    fn xrec_matches_current_after_insert() {
        let mut rec = make_table();
        rec.field_set(1, Value::Integer(99));
        rec.field_set(2, Value::Text("NewRow".to_string()));
        rec.insert(false).unwrap();
        assert_eq!(
            rec.x_rec_field(2),
            Some(&Value::Text("NewRow".to_string())),
            "xRec after Insert must reflect the inserted row (BC behaviour); got: {:?}",
            rec.x_rec_field(2)
        );
    }

    #[test]
    fn set_current_key_rebuilds_iteration_order() {
        let mut rec = MockRecord::new(99, "SortTest", vec![1]);
        for (no, priority) in [(10i64, 30i64), (20, 10), (30, 20)] {
            rec.field_set(1, Value::Integer(no));
            rec.field_set(3, Value::Integer(priority));
            rec.insert(false).unwrap();
        }

        assert!(rec.find_set().unwrap());
        let mut first_pass = vec![rec.field_get(1).unwrap().clone()];
        while rec.next(1).unwrap() != 0 {
            first_pass.push(rec.field_get(1).unwrap().clone());
        }
        assert_eq!(
            first_pass,
            vec![Value::Integer(10), Value::Integer(20), Value::Integer(30)]
        );

        rec.set_current_key(vec![3]);

        assert!(rec.find_set().unwrap());
        let mut second_pass = vec![rec.field_get(1).unwrap().clone()];
        while rec.next(1).unwrap() != 0 {
            second_pass.push(rec.field_get(1).unwrap().clone());
        }
        assert_eq!(
            second_pass,
            vec![Value::Integer(20), Value::Integer(30), Value::Integer(10)],
            "After SetCurrentKey, iter_set must be rebuilt in new sort order"
        );
    }

    /// A "Detail" table: fields 1=Doc No.(Code), 2=Line No.(Integer),
    /// 3=Amount, 4=Type, populated with three rows for ORD1 and one for ORD2.
    fn detail_table() -> MockRecord {
        let mut rec = MockRecord::new(50121, "Detail", vec![1, 2]);
        let rows = [
            ("ORD1", 1i64, 10i64, "Item"),
            ("ORD1", 2, 20, "Service"),
            ("ORD1", 3, 30, "Item"),
            ("ORD2", 1, 999, "Item"),
        ];
        for (doc, line, amt, typ) in rows {
            rec.field_set(1, Value::Code(doc.to_string()));
            rec.field_set(2, Value::Integer(line));
            rec.field_set(3, Value::Integer(amt));
            rec.field_set(4, Value::Code(typ.to_string()));
            rec.insert(false).unwrap();
        }
        rec
    }

    #[test]
    fn calc_flow_sum_with_field_eq() {
        let rec = detail_table();
        let conds = [(1, FlowFilter::Eq(Value::Code("ORD1".into())))];
        assert_eq!(
            rec.calc_flow(&conds, Some(3), FlowAgg::Sum),
            Ok(Value::Integer(60))
        );
    }

    #[test]
    fn calc_flow_count_and_exist() {
        let rec = detail_table();
        let conds = [(1, FlowFilter::Eq(Value::Code("ORD1".into())))];
        assert_eq!(
            rec.calc_flow(&conds, None, FlowAgg::Count),
            Ok(Value::Integer(3))
        );
        assert_eq!(
            rec.calc_flow(&conds, None, FlowAgg::Exist),
            Ok(Value::Boolean(true))
        );
        let none = [(1, FlowFilter::Eq(Value::Code("ZZZ".into())))];
        assert_eq!(
            rec.calc_flow(&none, None, FlowAgg::Count),
            Ok(Value::Integer(0))
        );
        assert_eq!(
            rec.calc_flow(&none, None, FlowAgg::Exist),
            Ok(Value::Boolean(false))
        );
    }

    #[test]
    fn calc_flow_const_filter_and_filter_expr() {
        let rec = detail_table();
        let const_conds = [
            (1, FlowFilter::Eq(Value::Code("ORD1".into()))),
            (4, FlowFilter::Eq(Value::Text("Item".into()))),
        ];
        assert_eq!(
            rec.calc_flow(&const_conds, Some(3), FlowAgg::Sum),
            Ok(Value::Integer(40))
        );

        let expr = filter::parse(">15").unwrap();
        let filter_conds = [
            (1, FlowFilter::Eq(Value::Code("ORD1".into()))),
            (3, FlowFilter::Expr(expr)),
        ];
        assert_eq!(
            rec.calc_flow(&filter_conds, Some(3), FlowAgg::Sum),
            Ok(Value::Integer(50))
        );
    }

    #[test]
    fn calc_flow_min_max_average() {
        let rec = detail_table();
        let conds = [(1, FlowFilter::Eq(Value::Code("ORD1".into())))];
        assert_eq!(
            rec.calc_flow(&conds, Some(3), FlowAgg::Min),
            Ok(Value::Integer(10))
        );
        assert_eq!(
            rec.calc_flow(&conds, Some(3), FlowAgg::Max),
            Ok(Value::Integer(30))
        );
        assert_eq!(
            rec.calc_flow(&conds, Some(3), FlowAgg::Average),
            Ok(Value::Decimal(dec!(20.0)))
        );
    }

    /// Field 1 is the key, field 2 is Closed (Boolean, default false) and
    /// field 3 is Amount (Integer, default 0).
    fn sparse_line_table() -> MockRecord {
        let defaults = HashMap::from([(2, Value::Boolean(false)), (3, Value::Integer(0))]);
        MockRecord::new(50101, "Line", vec![1]).with_field_defaults(defaults)
    }

    /// Insert a row with only `cells` assigned, as `Init` leaves a row.
    fn insert_sparse(rec: &mut MockRecord, key: i64, cells: &[(FieldNo, Value)]) {
        rec.init();
        rec.field_set(1, Value::Integer(key));
        for (field, value) in cells {
            rec.field_set(*field, value.clone());
        }
        rec.insert(false).expect("insert should succeed");
    }

    #[test]
    fn flowfield_const_false_matches_unassigned_boolean() {
        let mut rec = sparse_line_table();
        insert_sparse(&mut rec, 1, &[(2, Value::Boolean(false))]);
        insert_sparse(&mut rec, 2, &[]);
        insert_sparse(&mut rec, 3, &[(2, Value::Boolean(true))]);
        let conds = [(2, FlowFilter::Eq(Value::Boolean(false)))];
        assert_eq!(
            rec.calc_flow(&conds, None, FlowAgg::Count),
            Ok(Value::Integer(2))
        );
    }

    #[test]
    fn average_counts_unassigned_rows_as_zero() {
        let mut rec = sparse_line_table();
        insert_sparse(&mut rec, 1, &[(3, Value::Integer(10))]);
        insert_sparse(&mut rec, 2, &[]);
        assert_eq!(
            rec.calc_flow(&[], Some(3), FlowAgg::Average),
            Ok(Value::Decimal(dec!(5)))
        );
    }

    #[test]
    fn lookup_returns_first_row_zero() {
        let mut rec = sparse_line_table();
        insert_sparse(&mut rec, 1, &[]);
        insert_sparse(&mut rec, 2, &[(3, Value::Integer(7))]);
        assert_eq!(
            rec.calc_flow(&[], Some(3), FlowAgg::Lookup),
            Ok(Value::Integer(0))
        );
    }

    #[test]
    fn calc_flow_empty_defaults() {
        let rec = detail_table();
        let none = [(1, FlowFilter::Eq(Value::Code("ZZZ".into())))];
        assert_eq!(
            rec.calc_flow(&none, Some(3), FlowAgg::Sum),
            Ok(Value::Integer(0))
        );
        assert_eq!(
            rec.calc_flow(&none, Some(3), FlowAgg::Min),
            Ok(Value::Integer(0))
        );
        assert_eq!(
            rec.calc_flow(&none, Some(3), FlowAgg::Max),
            Ok(Value::Integer(0))
        );
        assert_eq!(
            rec.calc_flow(&none, Some(3), FlowAgg::Average),
            Ok(Value::Decimal(dec!(0.0)))
        );
        assert_eq!(
            rec.calc_flow(&none, Some(3), FlowAgg::Lookup),
            Ok(Value::Empty)
        );
    }

    #[test]
    fn calc_flow_sum_decimal_promotes() {
        let mut rec = MockRecord::new(1, "Dec", vec![1]);
        rec.field_set(1, Value::Integer(1));
        rec.field_set(2, Value::Integer(10));
        rec.insert(false).unwrap();
        rec.field_set(1, Value::Integer(2));
        rec.field_set(2, Value::Decimal(dec!(2.5)));
        rec.insert(false).unwrap();
        assert_eq!(
            rec.calc_flow(&[], Some(2), FlowAgg::Sum),
            Ok(Value::Decimal(dec!(12.5)))
        );
    }

    #[test]
    fn calc_flow_integer_overflow_is_an_error() {
        let mut rec = MockRecord::new(1, "Overflow", vec![1]);
        rec.field_set(1, Value::Integer(1));
        rec.field_set(2, Value::Integer(i64::MAX));
        rec.insert(false).unwrap();
        rec.field_set(1, Value::Integer(2));
        rec.field_set(2, Value::Integer(1));
        rec.insert(false).unwrap();

        assert_eq!(
            rec.calc_flow(&[], Some(2), FlowAgg::Sum),
            Err(RecordError::FlowArithmeticOverflow("Sum"))
        );
    }

    #[test]
    fn requested_trigger_execution_is_rejected_before_mutation() {
        let mut rec = MockRecord::new(1, "Triggered", vec![1]);
        rec.field_set(1, Value::Integer(1));
        assert_eq!(
            rec.insert(true),
            Err(RecordError::TriggerExecutionUnsupported("Insert"))
        );
        assert_eq!(rec.count(), 0);

        rec.insert(false).unwrap();
        rec.field_set(2, Value::Text("changed".into()));
        assert_eq!(
            rec.modify(true),
            Err(RecordError::TriggerExecutionUnsupported("Modify"))
        );
        assert_eq!(
            rec.delete(true),
            Err(RecordError::TriggerExecutionUnsupported("Delete"))
        );
        assert_eq!(rec.count(), 1);
    }

    #[test]
    fn invalid_find_direction_is_rejected() {
        let mut rec = detail_table();
        assert_eq!(
            rec.find("?"),
            Err(RecordError::InvalidFindDirection("?".to_string()))
        );
    }

    #[test]
    fn delete_all_removes_filtered_rows_in_one_pass() {
        let mut rec = make_table();
        for i in 1i64..=10 {
            insert_row(&mut rec, i, "x");
        }
        rec.set_range(1, Value::Integer(1), Value::Integer(4));
        assert_eq!(rec.delete_all(false), Ok(4));
        rec.reset();
        assert_eq!(rec.count(), 6, "only the filtered rows may be deleted");
        assert_eq!(
            rec.delete_all(true),
            Err(RecordError::TriggerExecutionUnsupported("Delete")),
            "trigger execution stays a live-BC capability"
        );
    }

    #[test]
    fn separate_views_have_independent_filters_and_cursors() {
        let mut rec = make_table();
        for i in 1i64..=5 {
            insert_row(&mut rec, i, "x");
        }
        let mut a = rec.new_view();
        let mut b = rec.new_view();
        rec.set_range_in(&mut a, 1, Value::Integer(1), Value::Integer(2));
        rec.set_range_in(&mut b, 1, Value::Integer(4), Value::Integer(5));
        assert_eq!(rec.count_in(&a), 2);
        assert_eq!(rec.count_in(&b), 2);
        assert!(rec.find_first_in(&mut a).unwrap());
        assert!(rec.find_first_in(&mut b).unwrap());
        assert_eq!(rec.field_get_in(&a, 1), Some(&Value::Integer(1)));
        assert_eq!(rec.field_get_in(&b, 1), Some(&Value::Integer(4)));
        // Advancing B must not disturb A's cursor.
        assert_eq!(rec.next_in(&mut b, 1).unwrap(), 1);
        assert_eq!(rec.next_in(&mut a, 1).unwrap(), 1);
        assert_eq!(rec.field_get_in(&a, 1), Some(&Value::Integer(2)));
    }

    #[test]
    fn code_primary_key_is_caseless_and_numeric_class_unifies() {
        let mut rec = MockRecord::new(1, "CodePk", vec![1]);
        rec.field_set(1, Value::Code("abc".into()));
        rec.insert(false).unwrap();
        rec.get(vec![Value::Code("ABC".into())])
            .expect("Get('ABC') must find the row stored under 'abc'");

        let mut num = MockRecord::new(2, "NumPk", vec![1]);
        num.field_set(1, Value::Decimal(dec!(5)));
        num.insert(false).unwrap();
        num.get(vec![Value::Integer(5)])
            .expect("an Integer key value must match a stored Decimal one");
    }

    #[test]
    fn unset_cell_matches_typed_zero_filters() {
        let mut rec = MockRecord::new(3, "Sparse", vec![1]);
        rec.field_set(1, Value::Integer(1));
        // Field 2 (Qty) intentionally never set.
        rec.insert(false).unwrap();
        rec.set_range(2, Value::Integer(0), Value::Integer(0));
        assert_eq!(
            rec.count(),
            1,
            "SetRange(Qty, 0) must match a row whose Qty was never assigned"
        );
        rec.reset();
        rec.set_range(2, Value::Integer(1), Value::Integer(9));
        assert_eq!(rec.count(), 0);
    }

    #[test]
    fn zero_like_covers_every_scalar_type() {
        // `unset_cell_matches_typed_zero_filters` above only exercises the
        // Integer arm. Each other arm needs its own check, since deleting
        // one falls through to the catch-all `_ => return None`.
        assert_eq!(
            zero_like(&Value::Decimal(dec!(5))),
            Some(Value::Decimal(Decimal::ZERO))
        );
        assert_eq!(
            zero_like(&Value::Boolean(true)),
            Some(Value::Boolean(false))
        );
        assert_eq!(
            zero_like(&Value::Text("x".to_string())),
            Some(Value::Text(String::new()))
        );
        assert_eq!(
            zero_like(&Value::Code("X".to_string())),
            Some(Value::Code(String::new()))
        );
        assert_eq!(zero_like(&Value::Date(100)), Some(Value::Date(0)));
        assert_eq!(zero_like(&Value::Time(100)), Some(Value::UndefinedTime));
        assert_eq!(zero_like(&Value::UndefinedTime), Some(Value::UndefinedTime));
        assert_eq!(zero_like(&Value::DateTime(100)), Some(Value::DateTime(0)));
        assert_eq!(zero_like(&Value::Duration(100)), Some(Value::Duration(0)));
        assert_eq!(zero_like(&Value::Char('x')), Some(Value::Char('\0')));
    }

    #[test]
    fn primary_key_len_matches_the_declared_key_field_count() {
        let composite = MockRecord::new(40, "Composite", vec![1, 2, 3]);
        assert_eq!(composite.primary_key_len(), 3);
        let single = make_table();
        assert_eq!(single.primary_key_len(), 1);
    }

    #[test]
    fn is_ascending_in_reports_the_current_direction() {
        let rec = make_table();
        let mut view = rec.new_view();
        assert!(
            rec.is_ascending_in(&view),
            "a fresh view iterates ascending"
        );
        rec.set_ascending_in(&mut view, false);
        assert!(
            !rec.is_ascending_in(&view),
            "ASCENDING(false) flips the direction"
        );
    }

    #[test]
    fn next_on_a_stale_empty_iter_set_returns_zero_without_panicking() {
        // `next_in`'s early return guards `target.clamp(0, iter_set.len() - 1)`,
        // which panics on an empty set (`clamp(0, -1)`). A view's cursor can go
        // stale like this if the set is cleared without a fresh Find; Next must
        // still report "no move" instead of panicking.
        let mut rec = make_table();
        insert_row(&mut rec, 1, "x");
        let mut view = rec.new_view();
        rec.find_first_in(&mut view).unwrap();
        view.iter_set.clear();
        assert_eq!(rec.next_in(&mut view, 5).unwrap(), 0);
    }

    #[test]
    fn modify_all_reports_the_number_of_rows_changed() {
        let mut rec = make_table();
        for i in 1i64..=3 {
            insert_row(&mut rec, i, "old");
        }
        let view = rec.new_view();
        let changed = rec
            .modify_all_in(&view, 2, Value::Text("new".to_string()), false)
            .unwrap();
        assert_eq!(changed, 3, "all three rows matched the unfiltered view");
    }

    #[test]
    fn calc_sum_keeps_an_integer_total_when_the_field_is_not_declared_decimal() {
        let mut rec = make_table();
        insert_row(&mut rec, 2, "x");
        insert_row(&mut rec, 3, "y");
        let view = rec.new_view();
        let total = rec.calc_sum_in(&view, 1).unwrap();
        assert_eq!(
            total,
            Value::Integer(5),
            "a field with no declared Decimal default sums as Integer"
        );
    }

    #[test]
    fn x_rec_returns_the_full_pre_modify_snapshot() {
        let mut rec = make_table();
        insert_row(&mut rec, 100, "OriginalName");
        rec.get(vec![Value::Integer(100)]).unwrap();
        rec.field_set(2, Value::Text("NewName".to_string()));
        rec.modify(false).unwrap();
        assert_eq!(
            rec.x_rec().get(&2),
            Some(&Value::Text("OriginalName".to_string()))
        );
    }

    #[test]
    fn calc_flow_min_max_keep_the_first_row_seen_on_a_numeric_tie() {
        // Two rows tie numerically (10 and 10.0) but store different `Value`
        // variants. `<`/`>` (not `<=`/`>=`) must keep the first-seen row, so
        // the aggregate's own `Value` type stays deterministic instead of
        // flipping to the later row on every tie.
        let mut rec = MockRecord::new(50200, "Ties", vec![1]);
        rec.field_set(1, Value::Integer(1));
        rec.field_set(2, Value::Integer(10));
        rec.insert(false).unwrap();
        rec.init();
        rec.field_set(1, Value::Integer(2));
        rec.field_set(2, Value::Decimal(dec!(10.0)));
        rec.insert(false).unwrap();

        assert_eq!(
            rec.calc_flow(&[], Some(2), FlowAgg::Min),
            Ok(Value::Integer(10)),
            "Min keeps the first-seen row on a tie"
        );
        assert_eq!(
            rec.calc_flow(&[], Some(2), FlowAgg::Max),
            Ok(Value::Integer(10)),
            "Max keeps the first-seen row on a tie too"
        );
    }

    #[test]
    fn flow_value_eq_rejects_unequal_booleans() {
        assert!(
            !flow_value_eq(&Value::Boolean(true), &Value::Boolean(false)),
            "true and false are not equal even by the caseless text fallback"
        );
        assert!(flow_value_eq(&Value::Boolean(true), &Value::Boolean(true)));
    }

    #[test]
    fn flow_text_covers_option_members_and_booleans() {
        assert_eq!(
            flow_text(&Value::Option {
                type_name: "Status".to_string(),
                member: "Open".to_string(),
                ordinal: 0,
            }),
            Some("Open".to_string())
        );
        assert_eq!(flow_text(&Value::Boolean(true)), Some("true".to_string()));
        assert_eq!(flow_text(&Value::Boolean(false)), Some("false".to_string()));
    }
}
