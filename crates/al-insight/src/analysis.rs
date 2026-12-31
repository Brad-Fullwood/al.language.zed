//! Table impact analysis for the AL insight engine.
//!
//! Given a table name, finds all objects in the workspace that interact with
//! it via: Record variable declarations, Record-typed parameters, TableRelation
//! and CalcFormula properties, source tables, data items, table elements,
//! `Database::` references and Extends relationships.
//!
//! Used by `al impact <TableName>` queries.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};

use serde::Serialize;

use al_symbols::{ObjectKind, SymbolIndex};

use crate::calls::{table_references_in_node, ObjectSummary, TableReference, TableReferenceKind};

/// How an object interacts with a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TableOperationKind {
    /// Object declares a Record variable of this table type.
    /// This enables Read (Get, FindSet, FindFirst, FindLast, CalcFields) and
    /// Write (Insert, Modify, Delete) operations.
    RecordVariable,
    RecordParameter,
    /// This object has a field with a TableRelation property pointing to the table.
    Relation,
    /// This object is a TableExtension that extends the target table.
    Extends,
    /// A page, report, query or XMLport whose `SourceTable` is this table.
    SourceTable,
    /// A FlowField whose `CalcFormula` reads this table (count, sum, lookup,
    /// exist, average, min, max). The hint names the field, the method and
    /// the filter fields.
    CalcFormula,
    /// A data item of a report or query, or a table element of an XMLport,
    /// that reads this table.
    DataItem,
    /// Code that names this table as `Database::X`, for example to open a
    /// RecordRef or to subscribe to a table event.
    DatabaseReference,
}

impl std::fmt::Display for TableOperationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TableOperationKind::RecordVariable => write!(f, "record_variable"),
            TableOperationKind::RecordParameter => write!(f, "record_parameter"),
            TableOperationKind::Relation => write!(f, "relation"),
            TableOperationKind::Extends => write!(f, "extends"),
            TableOperationKind::SourceTable => write!(f, "source_table"),
            TableOperationKind::CalcFormula => write!(f, "calc_formula"),
            TableOperationKind::DataItem => write!(f, "data_item"),
            TableOperationKind::DatabaseReference => write!(f, "database_reference"),
        }
    }
}

/// A single impact site: where an object touches the target table.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableImpact {
    pub operation: TableOperationKind,
    /// Optional: the name of the variable, parameter, or field that references the table.
    pub location_hint: Option<String>,
}

/// All impacts for one AL object.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectImpact {
    pub object_kind: String,
    pub object_name: String,
    pub package: String,
    pub impacts: Vec<TableImpact>,
}

/// Full result of a table impact query.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableImpactResult {
    /// The table name that was queried (normalized to original casing from index).
    pub table_name: String,
    /// All objects that reference this table, grouped by object.
    pub objects: Vec<ObjectImpact>,
    /// Total number of impact sites across all objects.
    pub total_impacts: usize,
}

/// Analyse all objects in the symbol index that interact with the named table.
///
/// Detects:
/// - `Extends`: TableExtension objects whose `extends` field matches the table name.
/// - `Relation`: Fields on any table/table-extension with a `TableRelation` property
///   pointing to the target table.
/// - `RecordVariable`: Global variables whose type is `Record "<TableName>"`.
/// - `RecordParameter`: Procedure parameters typed as `Record "<TableName>"`,
///   and codeunits whose `TableNo` is the table.
/// - `SourceTable`: Pages and other objects whose `SourceTable` is the table.
/// - `DataItem`: Report and query data items on the table.
///
/// Uses that no symbol entry records come from the source:
/// [`add_workspace_source_uses`] and [`add_package_source_uses`].
///
/// Results are grouped by object and sorted by object name for stable output.
pub fn table_impact(symbols: &SymbolIndex, table_name: &str) -> TableImpactResult {
    // All comparisons use `eq_ignore_ascii_case` so we can pass `table_name`
    // directly without allocating a lowercased copy. AL identifiers are ASCII.
    let canonical_name = symbols
        .get_by_name(table_name)
        .into_iter()
        .find(|e| e.kind == ObjectKind::Table)
        .map(|e| e.name.clone())
        .unwrap_or_else(|| table_name.to_string());

    let all_entries = symbols.all_entries();

    let mut by_object: HashMap<(String, String), ObjectImpact> = HashMap::new();

    for entry in &all_entries {
        let mut impacts: Vec<TableImpact> = Vec::new();

        if entry.kind == ObjectKind::TableExtension {
            if let Some(ref ext_target) = entry.extends {
                if ext_target.is_identifier(table_name) {
                    impacts.push(TableImpact {
                        operation: TableOperationKind::Extends,
                        location_hint: Some(format!("extends {}", ext_target)),
                    });
                }
            }
        }

        // A page listing the table as its SourceTable is the most common way a
        // workspace object consumes a table, and leaving it out reported
        // `totalImpacts: 0` for tables that were plainly in use.
        if matches!(
            entry.kind,
            ObjectKind::Page
                | ObjectKind::PageExtension
                | ObjectKind::Report
                | ObjectKind::ReportExtension
                | ObjectKind::Query
                | ObjectKind::XmlPort
        ) {
            if let Some(table) = symbols
                .table_property(entry, "SourceTable")
                .filter(|table| table.is_identifier(table_name))
            {
                impacts.push(TableImpact {
                    operation: TableOperationKind::SourceTable,
                    location_hint: Some(format!("SourceTable = {table}")),
                });
            }
        }

        if entry.kind == ObjectKind::Codeunit
            && symbols
                .table_property(entry, "TableNo")
                .is_some_and(|table| table.is_identifier(table_name))
        {
            impacts.push(TableImpact {
                operation: TableOperationKind::RecordParameter,
                location_hint: Some(format!("{}.OnRun(Rec)", entry.name)),
            });
        }

        for table in &entry.data_item_tables {
            if table.is_identifier(table_name) {
                impacts.push(TableImpact {
                    operation: TableOperationKind::DataItem,
                    location_hint: Some(format!("data item on {table}")),
                });
            }
        }

        if matches!(entry.kind, ObjectKind::Table | ObjectKind::TableExtension) {
            for field in &entry.fields {
                for prop in &field.properties {
                    if prop.name.eq_ignore_ascii_case("CalcFormula") {
                        if let Some(formula) = parse_calc_formula(&prop.value) {
                            if formula.table.is_identifier(table_name) {
                                impacts.push(TableImpact {
                                    operation: TableOperationKind::CalcFormula,
                                    location_hint: Some(formula.hint(&field.name)),
                                });
                            }
                        }
                    }
                    if prop.name.eq_ignore_ascii_case("TableRelation") {
                        // The conditional form names one table per branch;
                        // every branch is a relation to that table.
                        if extract_table_relation_tables(&prop.value)
                            .iter()
                            .any(|table_part| table_part.is_identifier(table_name))
                        {
                            impacts.push(TableImpact {
                                operation: TableOperationKind::Relation,
                                location_hint: Some(format!("field {}", field.name)),
                            });
                        }
                    }
                }
            }
        }

        for var in &entry.variables {
            if is_record_of(&var.type_name, table_name) {
                impacts.push(TableImpact {
                    operation: TableOperationKind::RecordVariable,
                    location_hint: Some(format!("var {}", var.name)),
                });
            }
        }

        for method in &entry.methods {
            for param in &method.parameters {
                if is_record_of(&param.type_name, table_name) {
                    impacts.push(TableImpact {
                        operation: TableOperationKind::RecordParameter,
                        location_hint: Some(format!(
                            "{}.{}({})",
                            entry.name, method.name, param.name
                        )),
                    });
                }
            }
        }

        if impacts.is_empty() {
            continue;
        }

        let kind_str = entry.kind.to_string();
        let key = (kind_str.clone(), entry.name.clone());
        let obj_entry = by_object.entry(key).or_insert_with(|| ObjectImpact {
            object_kind: kind_str,
            object_name: entry.name.clone(),
            package: entry.package.clone(),
            impacts: Vec::new(),
        });
        obj_entry.impacts.extend(impacts);
    }

    let mut result = TableImpactResult {
        table_name: canonical_name,
        objects: by_object.into_values().collect(),
        total_impacts: 0,
    };
    result.finish();
    result
}

impl TableImpactResult {
    /// Add `impacts` to the object, each hint once. The symbol entry and the
    /// source of an object can state the same use.
    fn add(&mut self, kind: &str, name: &str, package: &str, impacts: Vec<TableImpact>) {
        if impacts.is_empty() {
            return;
        }
        let index =
            match self.objects.iter().position(|object| {
                object.object_kind == kind && object.object_name.is_identifier(name)
            }) {
                Some(index) => index,
                None => {
                    self.objects.push(ObjectImpact {
                        object_kind: kind.to_string(),
                        object_name: name.to_string(),
                        package: package.to_string(),
                        impacts: Vec::new(),
                    });
                    self.objects.len() - 1
                }
            };
        let known = &mut self.objects[index].impacts;
        for impact in impacts {
            let same = |other: &TableImpact| {
                other.operation == impact.operation
                    && match (&other.location_hint, &impact.location_hint) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                        (a, b) => a == b,
                    }
            };
            if !known.iter().any(same) {
                known.push(impact);
            }
        }
    }

    /// Restore the object order and the total after objects were added.
    fn finish(&mut self) {
        self.objects.sort_by(|a, b| {
            a.object_name
                .as_bytes()
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(b.object_name.as_bytes().iter().map(u8::to_ascii_lowercase))
                .then_with(|| a.object_kind.cmp(&b.object_kind))
        });
        self.total_impacts = self.objects.iter().map(|o| o.impacts.len()).sum();
    }
}

/// The impacts of `table_name` among the references `references`.
fn reference_impacts(references: &[TableReference], table_name: &str) -> Vec<TableImpact> {
    references
        .iter()
        .filter(|reference| reference.table.is_identifier(table_name))
        .map(|reference| {
            let within = &reference.within;
            let (operation, hint) = match reference.kind {
                TableReferenceKind::DatabaseId => (
                    TableOperationKind::DatabaseReference,
                    if within.is_empty() {
                        format!("Database::{}", reference.table)
                    } else {
                        format!("Database::{} in {within}", reference.table)
                    },
                ),
                TableReferenceKind::TableElement => (
                    TableOperationKind::DataItem,
                    format!("table element {within}"),
                ),
                TableReferenceKind::Relation => {
                    (TableOperationKind::Relation, format!("field {within}"))
                }
            };
            TableImpact {
                operation,
                location_hint: Some(hint),
            }
        })
        .collect()
}

/// Add the uses that only the source inside a dependency package states:
/// record variables of its procedures, table elements, relations of page
/// controls and `Database::` references.
///
/// `objects` are the summarized objects of the packages. The summaries keep
/// variable names in lower case and hold a variable and a parameter alike, so
/// a parameter of a local procedure, which no symbol entry lists, is reported
/// as a variable.
pub fn add_package_source_uses<'a>(
    result: &mut TableImpactResult,
    symbols: &SymbolIndex,
    objects: impl IntoIterator<Item = &'a ObjectSummary>,
    table_name: &str,
) {
    for object in objects {
        let Ok(kind) = object.kind.parse::<ObjectKind>() else {
            continue;
        };
        let mut impacts = reference_impacts(&object.table_references, table_name);
        let globals = &object.head_calls.record_vars;
        for (name, table) in globals.iter() {
            if table.is_identifier(table_name) {
                impacts.push(record_variable(format!("var {name}")));
            }
        }
        let known_parameter = |procedure: &str, variable: &str| {
            let hint = format!("{}.{procedure}({variable})", object.name);
            result.objects.iter().any(|known| {
                known.object_name.is_identifier(&object.name)
                    && known.impacts.iter().any(|impact| {
                        impact.operation == TableOperationKind::RecordParameter
                            && impact
                                .location_hint
                                .as_deref()
                                .is_some_and(|known| known.eq_ignore_ascii_case(&hint))
                    })
            })
        };
        let mut seen = HashSet::new();
        for procedure in &object.procedures {
            let key = procedure.name.identifier_key();
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(declarations) = object.calls.get(&key) else {
                continue;
            };
            for (name, table) in declarations.iter().flat_map(|d| d.record_vars.iter()) {
                if table.is_identifier(table_name)
                    && globals.get(name) != Some(table)
                    && !known_parameter(&procedure.name, name)
                {
                    impacts.push(record_variable(format!("var {name} in {}", procedure.name)));
                }
            }
        }
        if impacts.is_empty() {
            continue;
        }
        let package = symbols
            .get_by_name(&object.name)
            .into_iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| entry.package.clone())
            .unwrap_or_default();
        result.add(&kind.to_string(), &object.name, &package, impacts);
    }
    result.finish();
}

fn record_variable(hint: String) -> TableImpact {
    TableImpact {
        operation: TableOperationKind::RecordVariable,
        location_hint: Some(hint),
    }
}

/// Add the uses that only the workspace source states to a [`table_impact`]
/// result: `Record <table>` variables, table elements, relations of page
/// controls and `Database::` references. Procedure-local variables and
/// object-level globals both count.
///
/// Workspace symbol entries leave `variables` empty, so the variables are
/// read from the source files here. Without this, a test codeunit whose only
/// use of Customer was two `Cust: Record Customer` locals did not appear at
/// all.
pub fn add_workspace_source_uses(
    result: &mut TableImpactResult,
    files: &al_source::file_index::FileIndex,
    table_name: &str,
) {
    let mut paths: Vec<std::path::PathBuf> = files
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    paths.sort();
    for path in paths {
        let Some((text, tree)) = files.get_cached_parse(&path) else {
            continue;
        };
        let objects = files
            .object_infos
            .get(&path)
            .map(|infos| infos.value().clone())
            .unwrap_or_default();
        let source = text.as_bytes();
        let object_kind = |object: &al_source::file_index::CachedObjectInfo| {
            object
                .kind
                .parse::<ObjectKind>()
                .map(|kind| kind.to_string())
                .unwrap_or_else(|_| object.kind.clone())
        };
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
            if node.kind() == "object_declaration" {
                let impacts =
                    reference_impacts(&table_references_in_node(node, source), table_name);
                if let Some(object) = objects
                    .iter()
                    .find(|object| object.range.start_byte == node.start_byte())
                {
                    result.add(&object_kind(object), &object.name, "workspace", impacts);
                }
            }
            if node.kind() != "regular_variable_declaration" {
                continue;
            }
            // Object-level globals have no enclosing procedure, so this is None for them.
            let procedure = std::iter::successors(node.parent(), |n| n.parent()).find(|n| {
                matches!(
                    n.kind(),
                    "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration"
                )
            });
            let is_record = node
                .child_by_field_name("type")
                .and_then(|ty| ty.utf8_text(source).ok())
                .is_some_and(|ty| is_record_of(ty, table_name));
            if !is_record {
                continue;
            }
            let Some(object) = objects.iter().find(|object| {
                object.range.start_byte <= node.start_byte()
                    && node.end_byte() <= object.range.end_byte
            }) else {
                continue;
            };
            let procedure_name = procedure.and_then(|procedure| {
                let name = procedure.child_by_field_name("name")?;
                let text = name.utf8_text(source).ok()?;
                Some(text.unquote_identifier().into_owned())
            });
            let mut cursor = node.walk();
            let names: Vec<String> = node
                .children_by_field_name("name", &mut cursor)
                .filter_map(|name| name.utf8_text(source).ok())
                .map(|name| name.unquote_identifier().into_owned())
                .collect();
            let impacts = names
                .into_iter()
                .map(|name| {
                    record_variable(match &procedure_name {
                        Some(procedure_name) => format!("var {name} in {procedure_name}"),
                        None => format!("var {name}"),
                    })
                })
                .collect();
            result.add(&object_kind(object), &object.name, "workspace", impacts);
        }
    }
    result.finish();
}

/// The workspace procedures that hold a `Record` of any of `tables`: as a
/// parameter, a local variable, or through an object-level global, which
/// makes every procedure of that object a user.
///
/// Returned as `(object kind, object name, procedure name)`, in the file
/// index's path order. Triggers are included under their trigger name.
pub fn workspace_procedures_using_tables(
    files: &al_source::file_index::FileIndex,
    tables: &[String],
) -> Vec<(ObjectKind, String, String)> {
    if tables.is_empty() {
        return Vec::new();
    }
    let mut paths: Vec<std::path::PathBuf> = files
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    paths.sort();
    let mut users = Vec::new();
    for path in paths {
        let Some((text, tree)) = files.get_cached_parse(&path) else {
            continue;
        };
        let objects = files
            .object_infos
            .get(&path)
            .map(|infos| infos.value().clone())
            .unwrap_or_default();
        let source = text.as_bytes();
        let holds_record = |node: tree_sitter::Node| {
            node.child_by_field_name("type")
                .and_then(|ty| ty.utf8_text(source).ok())
                .is_some_and(|ty| tables.iter().any(|table| is_record_of(ty, table)))
        };
        // Procedures per object, and whether the object has a global record.
        let mut procedures: Vec<(usize, tree_sitter::Node)> = Vec::new();
        let mut global_users: HashSet<usize> = HashSet::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
            let object_of = |node: tree_sitter::Node| {
                objects.iter().position(|object| {
                    object.range.start_byte <= node.start_byte()
                        && node.end_byte() <= object.range.end_byte
                })
            };
            match node.kind() {
                // Triggers (`OnRun`, a field's `OnValidate`) and subscribers
                // run code holding records as much as procedures do.
                "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                    if let Some(object) = object_of(node) {
                        procedures.push((object, node));
                    }
                }
                "regular_variable_declaration" if holds_record(node) => {
                    let in_body = std::iter::successors(node.parent(), |n| n.parent()).any(|n| {
                        matches!(
                            n.kind(),
                            "procedure_declaration"
                                | "trigger_declaration"
                                | "event_procedure_declaration"
                        )
                    });
                    if !in_body {
                        global_users.extend(object_of(node));
                    }
                }
                _ => {}
            }
        }
        for (object, procedure) in procedures {
            let uses = global_users.contains(&object) || {
                let mut stack = vec![procedure];
                let mut found = false;
                while let Some(node) = stack.pop() {
                    if matches!(node.kind(), "parameter" | "regular_variable_declaration")
                        && holds_record(node)
                    {
                        found = true;
                        break;
                    }
                    let mut cursor = node.walk();
                    stack.extend(node.children(&mut cursor));
                }
                found
            };
            if !uses {
                continue;
            }
            let info = &objects[object];
            let (Ok(kind), Some(name)) = (
                info.kind.parse::<ObjectKind>(),
                procedure
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(source).ok()),
            ) else {
                continue;
            };
            users.push((
                kind,
                info.name.clone(),
                name.unquote_identifier().into_owned(),
            ));
        }
    }
    users
}

/// Every table referenced by a `TableRelation` value, in declaration order.
///
/// AL's conditional form names one table per branch:
///
/// ```text
/// TableRelation = IF (Type = CONST(Item)) Item."No."
///                 ELSE IF (Type = CONST(Resource)) Resource."No."
///                 ELSE "G/L Account";
/// ```
///
/// The single-table helper used to feed the bare-identifier path the whole
/// value, so it returned the token `if` and *both* branch tables were missed by
/// table-impact and `RelatesTo` edges.
pub fn extract_table_relation_tables(value: &str) -> Vec<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if find_keyword(trimmed, "if") != Some(0) {
        return take_table_name(trimmed).0.into_iter().collect();
    }

    let mut tables = Vec::new();
    let mut rest = trimmed;
    // Each iteration consumes one `[IF (cond)] <Table>` branch. The bound is
    // the number of branches; a malformed value breaks out early.
    loop {
        rest = rest.trim_start();
        if find_keyword(rest, "if") == Some(0) {
            rest = rest["if".len()..].trim_start();
            let Some(close) = matching_paren(rest) else {
                break;
            };
            rest = &rest[close + 1..];
        }
        let (name, remainder) = take_table_name(rest);
        if let Some(name) = name {
            tables.push(name);
        }
        match find_keyword(remainder, "else") {
            Some(position) => rest = &remainder[position + "else".len()..],
            None => break,
        }
    }

    // Declaration order, deduplicated in place: the first branch is the
    // primary relation and callers taking the first element rely on it. Sorting
    // here used to make that the alphabetically first branch instead.
    let mut seen = std::collections::HashSet::new();
    tables.retain(|table| seen.insert(table.identifier_key()));
    tables
}

/// The parts of a FlowField `CalcFormula` that table impact needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcFormula<'a> {
    /// `count`, `sum`, `lookup`, `exist`, `average`, `min` or `max`, lowercased.
    pub method: String,
    /// The table the formula reads.
    pub table: &'a str,
    /// Fields of that table the formula filters on (left side of `WHERE`).
    pub filter_fields: Vec<&'a str>,
}

impl CalcFormula<'_> {
    /// `field X: sum (filter A, B)` for a table impact location hint.
    pub fn hint(&self, field_name: &str) -> String {
        if self.filter_fields.is_empty() {
            format!("field {field_name}: CalcFormula {}", self.method)
        } else {
            format!(
                "field {field_name}: CalcFormula {} (filter {})",
                self.method,
                self.filter_fields.join(", ")
            )
        }
    }
}

/// Parse `CalcFormula = <method>("<Table>"[.<Field>] [WHERE(<Field> = ..., ...)])`.
///
/// The grammar has no node for the formula: it is a plain property value, so
/// this reads the text with the same table-name helper as `TableRelation`.
/// A leading `-` (`-Sum(...)`) is allowed. Returns `None` for any other shape.
pub fn parse_calc_formula(value: &str) -> Option<CalcFormula<'_>> {
    const METHODS: [&str; 7] = ["count", "sum", "lookup", "exist", "average", "min", "max"];
    let text = value.trim().trim_start_matches('-').trim_start();
    let open = text.find('(')?;
    let method = text[..open].trim().to_ascii_lowercase();
    if !METHODS.contains(&method.as_str()) {
        return None;
    }
    let inner_end = matching_paren(&text[open..])? + open;
    let inner = &text[open + 1..inner_end];
    let (parts, rest) = take_name_path(inner);
    // `count` and `exist` read a table, the other methods a field of one.
    let table_parts = if matches!(method.as_str(), "count" | "exist") || parts.len() < 2 {
        &parts[..]
    } else {
        &parts[..parts.len() - 1]
    };
    let table = without_quotes(table_parts.last()?);
    if table.is_empty() {
        return None;
    }
    let filter_fields = match find_keyword(rest, "where") {
        Some(position) => {
            let after = rest[position + "where".len()..].trim_start();
            match matching_paren(after) {
                Some(close) => split_top_level_commas(&after[1..close])
                    .into_iter()
                    .filter_map(|condition| {
                        let name = condition.split('=').next()?.trim();
                        let name = name.trim_matches('"');
                        (!name.is_empty()).then_some(name)
                    })
                    .collect(),
                None => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    Some(CalcFormula {
        method,
        table,
        filter_fields,
    })
}

/// Split on commas outside parentheses and double quotes.
fn split_top_level_commas(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut quoted, mut start) = (0i32, false, 0usize);
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth -= 1,
            b',' if !quoted && depth == 0 => {
                parts.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Byte offset of the first whole-word, case-insensitive occurrence of `keyword`.
fn find_keyword(text: &str, keyword: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    debug_assert_eq!(lower.len(), text.len());
    let mut from = 0usize;
    while let Some(relative) = lower[from..].find(keyword) {
        let position = from + relative;
        let prev_ok = position == 0
            || !text[..position]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after = position + keyword.len();
        let next_ok = !text[after..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if prev_ok && next_ok {
            return Some(position);
        }
        from = after;
    }
    None
}

/// Byte offset of the `)` matching the `(` that `text` starts with.
fn matching_paren(text: &str) -> Option<usize> {
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0i32;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a leading table reference off `text`, returning `(name, remainder)`.
///
/// `Customer`, `"Sales Header"."No."` and `Ledger.Amount` name the table
/// first. A path of three or more parts starts with a namespace, and a
/// namespace has no quotes: the table is the first quoted part that another
/// part follows, otherwise the last part. That reads
/// `System.Environment.Company.Name` as a table `Name`, because the text does
/// not tell a field after an unquoted table from a table.
fn take_table_name(text: &str) -> (Option<&str>, &str) {
    let (parts, rest) = take_name_path(text);
    let table = match parts.as_slice() {
        [] => None,
        [first] | [first, _] => Some(*first),
        [namespace @ .., last] => namespace
            .iter()
            .find(|part| part.starts_with('"'))
            .or(Some(last))
            .copied(),
    };
    (table.map(without_quotes).filter(|t| !t.is_empty()), rest)
}

/// Split the dotted name that `text` starts with into its parts, quotes kept,
/// and return them with the remainder.
fn take_name_path(text: &str) -> (Vec<&str>, &str) {
    let text = text.trim_start();
    let path = crate::calls::leading_object_name(text);
    if path.is_empty() {
        // `'Customer'`, which AL accepts, and a malformed value.
        let end = text
            .find(|c: char| c.is_whitespace() || c == '.' || c == '(')
            .unwrap_or(text.len());
        let bare = text[..end].trim_matches('\'');
        let known = !bare.is_empty() && !bare.starts_with('"');
        return (known.then_some(bare).into_iter().collect(), &text[end..]);
    }
    let (mut parts, mut start, mut quoted) = (Vec::new(), 0, false);
    for (index, byte) in path.bytes().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b'.' if !quoted => {
                parts.push(&path[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&path[start..]);
    (parts, &text[path.len()..])
}

fn without_quotes(part: &str) -> &str {
    part.strip_prefix('"')
        .and_then(|part| part.strip_suffix('"'))
        .unwrap_or(part)
}

/// Returns true if `type_name` is a Record reference to `table_name`.
pub fn is_record_of(type_name: &str, table_name: &str) -> bool {
    record_table(type_name).is_some_and(|name| name.is_identifier(table_name))
}

/// The table a Record type names, for the type itself, a temporary record and
/// an array of records.
///
/// AL type strings from SymbolReference.json look like:
/// - `Record "Customer"`
/// - `Record Customer`
/// - `Record "Sales Header"`
pub fn record_table(type_name: &str) -> Option<&str> {
    let mut t = type_name.trim();
    // SymbolReference supplies a type string, not a parse tree. Split at
    // the AL delimiters so no fixed byte offset can split a Unicode name.
    if let Some((_, dimensions)) = t
        .split_once('[')
        .filter(|(kind, _)| kind.trim_end().eq_ignore_ascii_case("array"))
    {
        let (_, element) = dimensions.split_once(']')?;
        let (of, ty) = element.trim_start().split_once(char::is_whitespace)?;
        if !of.eq_ignore_ascii_case("of") {
            return None;
        }
        t = ty.trim_start();
    }
    let rest = match t.split_once(char::is_whitespace) {
        Some((prefix, rest)) if prefix.eq_ignore_ascii_case("Record") => rest.trim(),
        _ => return None,
    };
    // Only a separate keyword after the table name modifies the type.
    let rest = match rest.rsplit_once(char::is_whitespace) {
        Some((name, modifier)) if modifier.eq_ignore_ascii_case("temporary") => name.trim_end(),
        _ => rest,
    };
    let name = al_syntax::name_without_namespace(rest)
        .trim_matches('"')
        .trim_matches('\'');
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A codeunit whose only use of a table is procedure-local variables.
    #[test]
    fn local_record_variables_count_as_table_uses() {
        let files = al_source::file_index::FileIndex::new();
        files.add_file(
            std::path::PathBuf::from("/ws/LoyaltyTest.Codeunit.al"),
            "codeunit 50103 \"Loyalty Test\"\n{\n    var\n        Global: Record Item;\n\n    procedure TierCanBeCleared()\n    var\n        Cust, Other: Record Customer;\n        Count: Integer;\n    begin\n    end;\n}\n"
                .to_string(),
        );
        let mut result = table_impact(&SymbolIndex::new(), "Customer");

        add_workspace_source_uses(&mut result, &files, "Customer");

        assert_eq!(result.objects.len(), 1, "{result:#?}");
        assert_eq!(result.objects[0].object_name, "Loyalty Test");
        let hints: Vec<_> = result.objects[0]
            .impacts
            .iter()
            .filter_map(|impact| impact.location_hint.clone())
            .collect();
        assert_eq!(
            hints,
            vec![
                "var Cust in TierCanBeCleared",
                "var Other in TierCanBeCleared"
            ]
        );
        assert_eq!(result.total_impacts, 2);
    }

    /// Workspace entries carry no globals, so an object-level `Record`
    /// global is read from the source like a local.
    #[test]
    fn workspace_object_global_record_counts_as_table_use() {
        let files = al_source::file_index::FileIndex::new();
        files.add_file(
            std::path::PathBuf::from("/ws/C.Codeunit.al"),
            "codeunit 50100 C\n{\n    var\n        A, B: Record Customer;\n\n    procedure Run()\n    begin\n        B.Modify();\n    end;\n}\n"
                .to_string(),
        );
        let mut result = table_impact(&SymbolIndex::new(), "Customer");

        add_workspace_source_uses(&mut result, &files, "Customer");

        let hints: Vec<_> = result
            .objects
            .iter()
            .flat_map(|object| &object.impacts)
            .filter_map(|impact| impact.location_hint.clone())
            .collect();
        assert_eq!(hints, vec!["var A", "var B"], "{result:#?}");
    }

    /// A page in a package stores the id of its source table, not its name.
    #[test]
    fn a_packaged_page_names_its_source_table_by_id() {
        let index = SymbolIndex::new();
        let page = |id, name: &str, table: &str| {
            let mut page = base_entry(ObjectKind::Page, id, name);
            page.properties = vec![PropertyValue {
                name: "SourceTable".to_string(),
                value: table.to_string(),
            }];
            page
        };
        index.add_entries(&[
            base_entry(ObjectKind::Table, 36, "Sales Header"),
            base_entry(ObjectKind::Table, 27, "Item"),
            page(45, "Sales List", "36"),
            page(31, "Item List", "27"),
        ]);

        let result = table_impact(&index, "Sales Header");

        assert_eq!(
            uses(&result),
            [("Sales List", "SourceTable = Sales Header")]
        );
    }

    #[test]
    fn data_items_and_table_no_count_as_table_uses() {
        let index = SymbolIndex::new();
        let mut report = base_entry(ObjectKind::Report, 205, "Order Confirmation");
        report.data_item_tables = vec!["Sales Header".to_string(), "Sales Line".to_string()];
        let mut codeunit = base_entry(ObjectKind::Codeunit, 80, "Sales-Post");
        codeunit.properties = vec![PropertyValue {
            name: "TableNo".to_string(),
            value: "36".to_string(),
        }];
        index.add_entries(&[
            base_entry(ObjectKind::Table, 36, "Sales Header"),
            report,
            codeunit,
        ]);

        let result = table_impact(&index, "Sales Header");

        assert_eq!(
            uses(&result),
            [
                ("Order Confirmation", "data item on Sales Header"),
                ("Sales-Post", "Sales-Post.OnRun(Rec)"),
            ]
        );
    }

    const SOURCE_USES: &str = r#"
codeunit 50110 "Order Check"
{
    procedure Check(var Header: Record "Sales Header")
    var
        Archive: Record Microsoft.Sales.Document."Sales Header" temporary;
        Line: Record "Sales Line";
    begin
        Open(Database::"Sales Header");
        Open(DATABASE::Microsoft.Sales.Document."Sales Header");
        Open(Database::"Sales Line");
    end;
}

xmlport 50111 "Order Export"
{
    schema
    {
        textelement(Root)
        {
            tableelement(Order; "Sales Header")
            {
            }
        }
    }
}

page 50112 "Order Picker"
{
    layout
    {
        area(Content)
        {
            field(OrderNo; OrderNo)
            {
                TableRelation = if (Open = const(true)) "Sales Header" else "Sales Header Archive";
            }
        }
    }
}
"#;

    /// The source of a package and of the workspace answer alike. The package
    /// summary holds variable names in lower case, and the parameter comes
    /// from the symbol entry.
    #[test]
    fn uses_that_only_the_source_states_are_found() {
        let index = SymbolIndex::new();
        let mut check = base_entry(ObjectKind::Codeunit, 50110, "Order Check");
        check.methods = vec![MethodSymbol {
            name: "Check".to_string(),
            parameters: vec![ParameterSymbol {
                name: "Header".to_string(),
                type_name: "Record \"Sales Header\"".to_string(),
                is_var: true,
            }],
            return_type: None,
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        index.add_entries(&[base_entry(ObjectKind::Table, 36, "Sales Header"), check]);
        let expected = |variable| {
            [
                ("Order Check", "Order Check.Check(Header)"),
                ("Order Check", "Database::Sales Header in Check"),
                ("Order Check", variable),
                ("Order Export", "table element Order"),
                ("Order Picker", "field OrderNo"),
            ]
        };

        let mut package = table_impact(&index, "Sales Header");
        let tree = al_syntax::AlParser::parse_quick(SOURCE_USES).tree;
        let summary = crate::calls::SourceFileSummary::from_tree("Order.al", &tree, SOURCE_USES);
        add_package_source_uses(&mut package, &index, summary.objects.iter(), "sales header");
        assert_eq!(uses(&package), expected("var archive in Check"));
        assert_eq!(package.total_impacts, 5);

        let files = al_source::file_index::FileIndex::new();
        files.add_file("/ws/Order.al".into(), SOURCE_USES.to_string());
        let mut workspace = table_impact(&index, "Sales Header");
        add_workspace_source_uses(&mut workspace, &files, "sales header");
        assert_eq!(uses(&workspace), expected("var Archive in Check"));
    }

    fn uses(result: &TableImpactResult) -> Vec<(&str, &str)> {
        result
            .objects
            .iter()
            .flat_map(|object| {
                object.impacts.iter().map(|impact| {
                    (
                        object.object_name.as_str(),
                        impact.location_hint.as_deref().unwrap_or_default(),
                    )
                })
            })
            .collect()
    }

    use al_symbols::{
        AttributeSymbol, FieldSymbol, MethodSymbol, ObjectKind, ParameterSymbol, PropertyValue,
        SymbolEntry, SymbolIndex, VariableSymbol,
    };

    fn base_entry(kind: ObjectKind, id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn is_record_of_quoted() {
        assert!(is_record_of("Record \"Customer\"", "customer"));
        assert!(!is_record_of("Record \"Customer\"", "vendor"));
    }

    #[test]
    fn is_record_of_unquoted() {
        assert!(is_record_of("Record Customer", "customer"));
    }

    #[test]
    fn is_record_of_multi_word() {
        assert!(is_record_of("Record \"Sales Header\"", "sales header"));
        assert!(!is_record_of("Record \"Sales Header\"", "customer"));
    }

    #[test]
    fn is_record_of_not_record() {
        assert!(!is_record_of("Codeunit \"Sales-Post\"", "sales-post"));
        assert!(!is_record_of("Integer", "integer"));
        assert!(!is_record_of("", ""));
    }

    #[test]
    fn is_record_of_empty_table_name_never_matches() {
        // A query with an empty table name must never return true, even if the
        // type string is "Record " (Record followed by a space, no actual name).
        assert!(!is_record_of("Record ", ""));
        assert!(!is_record_of("Record \"\"", ""));
        assert!(!is_record_of("Record Customer", ""));
    }

    #[test]
    fn detects_table_extension() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");
        let mut cust_ext = base_entry(ObjectKind::TableExtension, 50100, "Cust Ext");
        cust_ext.extends = Some("Customer".to_string());

        index.add_entries(&[customer, cust_ext]);

        let result = table_impact(&index, "Customer");
        assert_eq!(result.table_name, "Customer");

        let ext_obj = result
            .objects
            .iter()
            .find(|o| o.object_name == "Cust Ext")
            .expect("Cust Ext should appear in results");
        assert!(ext_obj
            .impacts
            .iter()
            .any(|i| i.operation == TableOperationKind::Extends));
    }

    #[test]
    fn detects_a_page_source_table() {
        let index = SymbolIndex::new();

        let staging = base_entry(ObjectKind::Table, 50130, "Work Order Staging");
        let mut card = base_entry(ObjectKind::Page, 50130, "Work Order Card");
        card.properties = vec![al_symbols::PropertyValue {
            name: "SourceTable".to_string(),
            value: "\"Work Order Staging\"".to_string(),
        }];

        index.add_entries(&[staging, card]);

        let result = table_impact(&index, "Work Order Staging");
        assert_eq!(
            result.total_impacts, 1,
            "a page using the table as SourceTable is an impact: {result:?}"
        );
        let page = result
            .objects
            .iter()
            .find(|o| o.object_name == "Work Order Card")
            .expect("the page must appear in the result");
        assert!(page
            .impacts
            .iter()
            .any(|i| i.operation == TableOperationKind::SourceTable));
    }

    #[test]
    fn a_page_on_another_table_is_not_an_impact() {
        let index = SymbolIndex::new();
        let mut card = base_entry(ObjectKind::Page, 50131, "Item Card");
        card.properties = vec![al_symbols::PropertyValue {
            name: "SourceTable".to_string(),
            value: "Item".to_string(),
        }];
        index.add_entries(&[
            base_entry(ObjectKind::Table, 50130, "Work Order Staging"),
            card,
        ]);

        assert_eq!(table_impact(&index, "Work Order Staging").total_impacts, 0);
    }

    #[test]
    fn detects_table_relation() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");

        let mut sales_header = base_entry(ObjectKind::Table, 36, "Sales Header");
        sales_header.fields = vec![FieldSymbol {
            id: 2,
            name: "Sell-to Customer No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![PropertyValue {
                name: "TableRelation".to_string(),
                value: "Customer".to_string(),
            }],
        }];

        index.add_entries(&[customer, sales_header]);

        let result = table_impact(&index, "Customer");

        let sh = result
            .objects
            .iter()
            .find(|o| o.object_name == "Sales Header")
            .expect("Sales Header should appear");
        assert!(sh
            .impacts
            .iter()
            .any(|i| i.operation == TableOperationKind::Relation));
        assert!(sh.impacts.iter().any(|i| i
            .location_hint
            .as_deref()
            .unwrap_or("")
            .contains("Sell-to Customer No.")));
    }

    #[test]
    fn detects_record_variable() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");

        let mut posting_cu = base_entry(ObjectKind::Codeunit, 80, "Sales-Post");
        posting_cu.variables = vec![VariableSymbol {
            name: "Cust".to_string(),
            type_name: "Record \"Customer\"".to_string(),
            is_protected: false,
        }];

        index.add_entries(&[customer, posting_cu]);

        let result = table_impact(&index, "Customer");

        let cu_impact = result
            .objects
            .iter()
            .find(|o| o.object_name == "Sales-Post")
            .expect("Sales-Post should appear");
        assert!(cu_impact
            .impacts
            .iter()
            .any(|i| i.operation == TableOperationKind::RecordVariable));
        assert!(cu_impact.impacts.iter().any(|i| i
            .location_hint
            .as_deref()
            .unwrap_or("")
            .contains("Cust")));
    }

    #[test]
    fn detects_record_parameter() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");

        let mut utility_cu = base_entry(ObjectKind::Codeunit, 50100, "Cust Util");
        utility_cu.methods = vec![MethodSymbol {
            name: "ProcessCustomer".to_string(),
            parameters: vec![ParameterSymbol {
                name: "Cust".to_string(),
                type_name: "Record \"Customer\"".to_string(),
                is_var: true,
            }],
            return_type: None,
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];

        index.add_entries(&[customer, utility_cu]);

        let result = table_impact(&index, "Customer");

        let cu_impact = result
            .objects
            .iter()
            .find(|o| o.object_name == "Cust Util")
            .expect("Cust Util should appear");
        assert!(cu_impact
            .impacts
            .iter()
            .any(|i| i.operation == TableOperationKind::RecordParameter));
    }

    #[test]
    fn no_impact_when_unrelated() {
        let index = SymbolIndex::new();
        index.add_entries(&[base_entry(ObjectKind::Table, 18, "Customer")]);

        let result = table_impact(&index, "Customer");
        assert!(result.objects.is_empty());
        assert_eq!(result.total_impacts, 0);
    }

    #[test]
    fn canonical_name_from_index() {
        let index = SymbolIndex::new();
        index.add_entries(&[base_entry(ObjectKind::Table, 18, "Customer")]);

        let result = table_impact(&index, "CUSTOMER");
        assert_eq!(result.table_name, "Customer");
    }

    #[test]
    fn total_impacts_counts_all_sites() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");

        let mut cu = base_entry(ObjectKind::Codeunit, 50100, "Multi");
        cu.variables = vec![
            VariableSymbol {
                name: "C1".to_string(),
                type_name: "Record \"Customer\"".to_string(),
                is_protected: false,
            },
            VariableSymbol {
                name: "C2".to_string(),
                type_name: "Record \"Customer\"".to_string(),
                is_protected: false,
            },
        ];

        let mut cust_ext = base_entry(ObjectKind::TableExtension, 50101, "CE");
        cust_ext.extends = Some("Customer".to_string());

        index.add_entries(&[customer, cu, cust_ext]);

        let result = table_impact(&index, "Customer");
        // 2 record vars from Multi + 1 extends from CE
        assert_eq!(result.total_impacts, 3);
    }

    #[test]
    fn extract_table_relation_bare_identifier() {
        assert_eq!(extract_table_relation_tables("Customer"), vec!["Customer"]);
    }

    #[test]
    fn extract_table_relation_quoted_identifier() {
        assert_eq!(
            extract_table_relation_tables(r#""Customer""#),
            vec!["Customer"]
        );
    }

    #[test]
    fn extract_table_relation_quoted_multi_word() {
        assert_eq!(
            extract_table_relation_tables(r#""Sales Header""#),
            vec!["Sales Header"]
        );
    }

    #[test]
    fn extract_table_relation_table_dot_field() {
        assert_eq!(
            extract_table_relation_tables(r#""Customer"."No.""#),
            vec!["Customer"]
        );
    }

    #[test]
    fn extract_table_relation_bare_with_where_clause() {
        // Real AL: `Customer WHERE("Blocked" = CONST(""))`. Prior code did
        // not split on whitespace, so this fell through and never matched.
        assert_eq!(
            extract_table_relation_tables(r#"Customer WHERE("Blocked" = CONST(""))"#),
            vec!["Customer"]
        );
    }

    #[test]
    fn extract_table_relation_quoted_with_where_clause() {
        assert_eq!(
            extract_table_relation_tables(r#""Item" WHERE("Type" = CONST(Inventory))"#),
            vec!["Item"]
        );
    }

    #[test]
    fn extract_table_relation_quoted_multiword_with_filter() {
        assert_eq!(
            extract_table_relation_tables(
                r#""Sales Header" WHERE("Document Type" = CONST(Order))"#
            ),
            vec!["Sales Header"]
        );
    }

    #[test]
    fn extract_table_relation_rejects_empty() {
        assert_eq!(extract_table_relation_tables(""), Vec::<&str>::new());
        assert_eq!(extract_table_relation_tables(r#""""#), Vec::<&str>::new());
        assert_eq!(extract_table_relation_tables("   "), Vec::<&str>::new());
    }

    #[test]
    fn table_impact_detects_relation_with_where_clause() {
        // Regression: TableRelation = `"Customer" WHERE("Blocked" = CONST(""))`
        // must be detected as an impact on Customer.
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");
        let mut sales_header = base_entry(ObjectKind::Table, 36, "Sales Header");
        sales_header.fields = vec![FieldSymbol {
            id: 2,
            name: "Sell-to Customer No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![PropertyValue {
                name: "TableRelation".to_string(),
                value: r#""Customer" WHERE("Blocked" = CONST(""))"#.to_string(),
            }],
        }];
        index.add_entries(&[customer, sales_header]);

        let result = table_impact(&index, "Customer");
        let sh = result
            .objects
            .iter()
            .find(|o| o.object_name == "Sales Header")
            .expect("Sales Header must show up as impacted via WHERE-clause relation");
        assert!(
            sh.impacts
                .iter()
                .any(|i| i.operation == TableOperationKind::Relation),
            "Relation impact must be detected even when filter clause is present"
        );
    }

    #[test]
    fn is_record_of_reads_temporary_records_and_arrays() {
        assert!(is_record_of("Record Customer temporary", "customer"));
        assert!(is_record_of(
            "Record \"Sales Header\" Temporary",
            "sales header"
        ));
        assert!(is_record_of("array[5] of Record Customer", "customer"));
        assert!(is_record_of(
            "Array[2, 3] of Record Customer temporary",
            "customer"
        ));
        // A table that is itself named Temporary keeps its name.
        assert!(is_record_of("Record Temporary", "temporary"));
        assert!(!is_record_of("array[5] of Integer", "integer"));
    }

    #[test]
    fn table_names_keep_a_temporary_suffix_and_unicode_type_names_are_safe() {
        assert_eq!(
            record_table("Record CustomerTemporary"),
            Some("CustomerTemporary")
        );
        assert_eq!(record_table("Record Sales.Temporary"), Some("Temporary"));
        assert_eq!(
            record_table("Record Sales.Temporary temporary"),
            Some("Temporary")
        );
        assert_eq!(
            record_table("Array [2,3]\tof\tRecord\tCustomer"),
            Some("Customer")
        );
        for other in [
            "TestÜ",
            "Type😀",
            "arrayoid of Record Customer",
            "array[3] as Record Customer",
        ] {
            assert_eq!(record_table(other), None, "{other}");
        }
    }

    #[test]
    fn is_record_of_handles_tab_separator() {
        // Prior code split on a literal space only; tab-separated type strings
        // from external symbol JSON would fall through.
        assert!(is_record_of("Record\t\"Customer\"", "customer"));
    }

    #[test]
    fn method_attributes_not_treated_as_record_refs() {
        let index = SymbolIndex::new();

        let customer = base_entry(ObjectKind::Table, 18, "Customer");

        // A codeunit with an EventSubscriber — shouldn't show up as record reference
        let mut cu = base_entry(ObjectKind::Codeunit, 50100, "MySub");
        cu.methods = vec![MethodSymbol {
            name: "HandlePost".to_string(),
            parameters: vec![],
            return_type: None,
            attributes: vec![AttributeSymbol {
                name: "EventSubscriber".to_string(),
                arguments: vec![
                    "ObjectType::Codeunit".to_string(),
                    "Codeunit::\"Sales-Post\"".to_string(),
                    "'OnAfterPost'".to_string(),
                ],
            }],
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];

        index.add_entries(&[customer, cu]);

        let result = table_impact(&index, "Customer");
        assert!(result.objects.is_empty());
    }

    /// AL's conditional form names one table per branch; the bare-identifier
    /// path used to return the token `if` and miss both branch tables.
    #[test]
    fn extract_table_relation_tables_handles_the_conditional_form() {
        let value =
            r#"IF (Type=CONST(Item)) Item."No." ELSE IF (Type=CONST(Resource)) Resource."No.""#;
        assert_eq!(
            extract_table_relation_tables(value),
            vec!["Item", "Resource"]
        );
    }

    #[test]
    fn extract_table_relation_tables_handles_a_trailing_else_branch() {
        let value = r#"IF (Type=CONST(Item)) Item ELSE "G/L Account""#;
        assert_eq!(
            extract_table_relation_tables(value),
            vec!["Item", "G/L Account"]
        );
    }

    #[test]
    fn extract_table_relation_tables_handles_conditional_branches_with_where() {
        let value = r#"IF (Type=CONST(Item)) Item WHERE("Blocked"=CONST(false)) ELSE Resource"#;
        assert_eq!(
            extract_table_relation_tables(value),
            vec!["Item", "Resource"]
        );
    }

    /// The doc promises declaration order, so the first element is the primary
    /// relation. Sorting made that wrong: `Apple` came back first for a relation
    /// whose first branch is `Zebra`.
    #[test]
    fn extract_table_relation_tables_keeps_declaration_order() {
        let value = r#"IF (Type=CONST(Zebra)) Zebra."No." ELSE IF (Type=CONST(Apple)) Apple."No.""#;
        assert_eq!(
            extract_table_relation_tables(value),
            vec!["Zebra", "Apple"],
            "branches must come back in the order they are declared"
        );
    }

    #[test]
    fn extract_table_relation_tables_drops_a_repeated_branch_table() {
        let value = r#"IF (Type=CONST(A)) Item ELSE IF (Type=CONST(B)) Item ELSE Resource"#;
        assert_eq!(
            extract_table_relation_tables(value),
            vec!["Item", "Resource"]
        );
    }

    #[test]
    fn extract_table_relation_tables_keeps_the_simple_form_intact() {
        assert_eq!(extract_table_relation_tables("Customer"), vec!["Customer"]);
        assert_eq!(
            extract_table_relation_tables(r#""Sales Header" WHERE("Document Type"=CONST(Order))"#),
            vec!["Sales Header"]
        );
        assert!(extract_table_relation_tables("").is_empty());
    }

    /// The list al-runtime's CalcFormula parser test reads too, so the two
    /// parsers accept the same formulas.
    #[test]
    fn parse_calc_formula_matches_the_shared_formula_list() {
        let list = include_str!("../../al-runtime/tests/fixtures/calc_formulas.txt");
        for line in list
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let (expect, formula) = line
                .split_once('\t')
                .expect("accept or reject, a tab, a formula");
            assert_eq!(
                parse_calc_formula(formula).is_some(),
                expect == "accept",
                "{formula}"
            );
        }
    }

    #[test]
    fn parse_calc_formula_reads_table_method_and_filters() {
        let f = parse_calc_formula(
            r#"count("PTE Log" where("Doc No." = field("No."), Type = const(Order), "Line" = filter(1,2)))"#,
        )
        .unwrap();
        assert_eq!(f.method, "count");
        assert_eq!(f.table, "PTE Log");
        assert_eq!(f.filter_fields, vec!["Doc No.", "Type", "Line"]);
        let g = parse_calc_formula(r#"-Sum(Ledger.Amount where (Code = field(Code)))"#).unwrap();
        assert_eq!((g.method.as_str(), g.table), ("sum", "Ledger"));
        assert_eq!(g.filter_fields, vec!["Code"]);
        let e = parse_calc_formula(r#"exist("Cust. Ledger Entry")"#).unwrap();
        assert!(e.filter_fields.is_empty());
        assert!(parse_calc_formula("something(\"X\")").is_none());
    }

    #[test]
    fn a_namespace_in_a_formula_or_relation_is_not_the_table() {
        let table = |formula| parse_calc_formula(formula).unwrap().table.to_string();
        assert_eq!(
            table(
                r#"sum(Microsoft.Forecast."Forecast Entry"."Quantity (Base)" where("No." = field("No.")))"#
            ),
            "Forecast Entry"
        );
        assert_eq!(
            table(r#"lookup(System.Azure.Identity.Plan.Name where("Plan ID" = field("Plan ID")))"#),
            "Plan"
        );
        assert_eq!(table(r#"exist(Microsoft.Inventory.Item.Item)"#), "Item");
        assert_eq!(
            table(r#"count(Microsoft.Sales."Sales Line")"#),
            "Sales Line"
        );

        assert_eq!(
            extract_table_relation_tables(
                r#"if (Type = const(Item)) Microsoft.Inventory."Item Variant".Code where("Item No." = field("No.")) else if (Type = const(Order)) Microsoft.Sales.Document."Sales Header" else Item."No.""#
            ),
            ["Item Variant", "Sales Header", "Item"]
        );
    }

    #[test]
    fn table_impact_lists_calc_formula_fields_in_tables_and_extensions() {
        let calc_field = |name: &str, formula: &str| FieldSymbol {
            id: 1,
            name: name.to_string(),
            type_name: "Integer".to_string(),
            properties: vec![PropertyValue {
                name: "CalcFormula".to_string(),
                value: formula.to_string(),
            }],
        };
        let mut table = base_entry(ObjectKind::Table, 50000, "Header");
        table.fields = vec![calc_field(
            "Lines",
            r#"count("Target Log" where("Doc" = field("No.")))"#,
        )];
        let mut ext = base_entry(ObjectKind::TableExtension, 50001, "Header Ext");
        ext.extends = Some("Header".to_string());
        ext.fields = vec![
            calc_field(
                "Total",
                r#"sum("Target Log".Amount where(Kind = const(A)))"#,
            ),
            calc_field("Other", r#"count("Elsewhere")"#),
        ];
        let index = SymbolIndex::new();
        index.add_entries(&[table, ext]);
        let result = table_impact(&index, "Target Log");
        let hints: Vec<_> = result
            .objects
            .iter()
            .flat_map(|o| o.impacts.iter())
            .filter(|i| i.operation == TableOperationKind::CalcFormula)
            .filter_map(|i| i.location_hint.clone())
            .collect();
        assert_eq!(
            hints,
            vec![
                "field Lines: CalcFormula count (filter Doc)",
                "field Total: CalcFormula sum (filter Kind)"
            ]
        );
    }
}
