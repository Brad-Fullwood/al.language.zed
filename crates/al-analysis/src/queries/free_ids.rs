//! Free object ID, table field number and enum ordinal allocation.
//!
//! Answers the question every new AL object starts with: which number may I
//! use? The inputs are the `idRanges` in `app.json`, every object declared in
//! the workspace (including the second and later objects in a multi-object
//! file), and the objects a dependency package already occupies inside those
//! same ranges.
//!
//! Three allocation domains, one range engine:
//!
//! - **Object IDs** are unique per object kind. `table 50100` and `page 50100`
//!   coexist, so the used set is collected per kind.
//! - **Table fields.** A table owns its own field numbers. A `tableextension`
//!   must place its fields inside the app's `idRanges`, and must avoid the
//!   numbers used by the base table and by every other extension of that base
//!   table visible in the workspace or in a loaded package.
//! - **Enum values.** Same split: an `enum` owns its ordinals, an
//!   `enumextension` allocates inside `idRanges` and avoids the base enum and
//!   the other extensions of it.
//!
//! Output is deliberately small. The used set is summarised as counts; the
//! caller asks for the full list with `include_used`.

use crate::resolution::workspace_objects::{declared_namespace, object_namespace};
use al_syntax::IdentifierText;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use al_source::file_index::incomplete_index_warning;
use al_symbols::ObjectKind;
use al_workspace::Workspace;

/// How many numbers a single call will hand out.
pub const MAX_COUNT: usize = 100;

/// A half-open-free-of-surprises inclusive `[from, to]` ID range from `app.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IdRange {
    pub from: i64,
    pub to: i64,
}

impl IdRange {
    #[must_use]
    pub fn capacity(&self) -> i64 {
        self.to.saturating_sub(self.from).saturating_add(1).max(0)
    }

    #[must_use]
    pub fn contains(&self, id: i64) -> bool {
        id >= self.from && id <= self.to
    }
}

/// One declared range. `used` and `free` count the numbers of one object kind,
/// or of one table or enum. The summary covers several kinds, which may each
/// use the same number, so its own ranges carry the capacity alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RangeUsage {
    pub from: i64,
    pub to: i64,
    /// Numbers the range holds. Every object kind can use each of them once.
    pub capacity: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free: Option<i64>,
}

/// The first `count` unused numbers inside `ranges`, in ascending order.
///
/// Ranges are visited in declaration order after being normalised, so an
/// `app.json` that lists 60000-60010 before 50000-50099 still allocates the
/// lower range first. Overlapping ranges never hand out the same number twice.
#[must_use]
pub fn free_in_ranges(ranges: &[IdRange], used: &BTreeSet<i64>, count: usize) -> Vec<i64> {
    let ranges = valid_ranges(ranges);
    let mut free = Vec::new();
    if count == 0 {
        return free;
    }
    for range in merged_ranges(&ranges) {
        for candidate in range.from..=range.to {
            if !used.contains(&candidate) {
                free.push(candidate);
                if free.len() == count {
                    return free;
                }
            }
        }
    }
    free
}

/// Occupancy per declared range. Reported in the order `app.json` declares
/// them, so a developer can match a row to the manifest line that produced it.
#[must_use]
pub fn range_usage(ranges: &[IdRange], used: &BTreeSet<i64>) -> Vec<RangeUsage> {
    let ranges = valid_ranges(ranges);
    ranges
        .iter()
        .map(|range| {
            let capacity = range.capacity();
            let used_here = used.iter().filter(|id| range.contains(**id)).count() as i64;
            RangeUsage {
                from: range.from,
                to: range.to,
                capacity,
                used: Some(used_here.min(capacity)),
                free: Some((capacity - used_here).max(0)),
            }
        })
        .collect()
}

/// Total capacity across the declared ranges, counting an overlap once.
#[must_use]
pub fn total_capacity(ranges: &[IdRange]) -> i64 {
    let ranges = valid_ranges(ranges);
    merged_ranges(&ranges)
        .iter()
        .fold(0_i64, |total, range| total.saturating_add(range.capacity()))
}

/// Ranges sorted ascending, with reversed and empty ones dropped.
fn normalized_ranges(ranges: &[IdRange]) -> Vec<IdRange> {
    let mut sorted: Vec<IdRange> = ranges.iter().copied().filter(|r| r.from <= r.to).collect();
    sorted.sort_by_key(|range| (range.from, range.to));
    sorted
}

/// The normalised ranges with overlapping ones joined, so each ID sits in
/// exactly one returned range.
fn merged_ranges(ranges: &[IdRange]) -> Vec<IdRange> {
    let mut merged: Vec<IdRange> = Vec::new();
    for range in normalized_ranges(ranges) {
        match merged.last_mut() {
            Some(last) if range.from <= last.to => last.to = last.to.max(range.to),
            _ => merged.push(range),
        }
    }
    merged
}

/// Drops each range that holds no ID (`from < 1` or `from > to`) and warns once
/// per dropped range.
fn valid_ranges(ranges: &[IdRange]) -> Vec<IdRange> {
    ranges
        .iter()
        .copied()
        .filter(|range| {
            let valid = range.from >= 1 && range.from <= range.to;
            if !valid {
                tracing::warn!(
                    from = range.from,
                    to = range.to,
                    "ignoring idRanges entry: it needs 1 <= from <= to"
                );
            }
            valid
        })
        .collect()
}

/// Free numbers across the merged ranges: their capacity minus the used
/// numbers inside them. Per-range counts would count an overlap twice.
fn free_count_in(ranges: &[IdRange], used: &BTreeSet<i64>) -> i64 {
    let merged = merged_ranges(ranges);
    let used_inside = used
        .iter()
        .filter(|id| merged.iter().any(|range| range.contains(**id)))
        .count() as i64;
    let capacity = merged
        .iter()
        .fold(0_i64, |total, range| total.saturating_add(range.capacity()));
    capacity - used_inside
}

/// A workspace or package object, reduced to what allocation needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRecord {
    pub kind: ObjectKind,
    pub id: i64,
    pub name: String,
    /// `extends` target for an extension object.
    pub extends: Option<String>,
    /// `(number, name)` for a table's fields or an enum's values.
    pub members: Vec<(i64, String)>,
    /// Package name, empty for a workspace object.
    pub package: String,
}

impl ObjectRecord {
    fn is_workspace(&self) -> bool {
        self.package.is_empty()
    }

    /// Label used in `sources`: the object name, qualified by package when the
    /// object is not the developer's own.
    fn source_label(&self) -> String {
        if self.is_workspace() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.package)
        }
    }
}

/// What the caller asked for.
#[derive(Debug, Clone, Default)]
pub struct FreeIdsQuery {
    /// Object kind to allocate an object ID for. `None` gives the per-kind summary.
    pub kind: Option<ObjectKind>,
    /// Table, table extension, enum or enum extension to allocate a member
    /// number in. Takes precedence over `kind`, which then only disambiguates
    /// the name.
    pub object: Option<String>,
    /// How many numbers to return.
    pub count: usize,
    /// Include the full used-number list in the result.
    pub include_used: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum FreeIdsError {
    #[error("no AL project is loaded, so app.json idRanges cannot be read")]
    NoProject,
    #[error("{0}")]
    Manifest(String),
    /// Carries the `ObjectKind` parse error, which already names the input and
    /// lists the valid kinds.
    #[error("{0}")]
    UnknownKind(String),
    #[error(
        "{kind} declarations are name-scoped and carry no object ID, so there is nothing to allocate"
    )]
    NameScopedKind { kind: ObjectKind },
    #[error(
        "object '{object}' was not found in the workspace or any loaded package; free-ids needs a table, tableextension, enum or enumextension"
    )]
    ObjectNotFound { object: String },
    #[error(
        "object '{object}' matches several declarations ({kinds}); specify the kind or qualify the name with its namespace"
    )]
    AmbiguousObject { object: String, kinds: String },
    #[error(
        "'{object}' is a {kind}; free-ids allocates member numbers only for table, tableextension, enum and enumextension"
    )]
    UnsupportedObjectKind { object: String, kind: ObjectKind },
    #[error("{0}")]
    Exhausted(String),
    /// A source file of the project is missing from the index, and it may
    /// declare any ID. Carries the warning that names the files.
    #[error(
        "{0} A missing file may use any ID, so no free ID is given. \
         Fix or move the named files and ask again"
    )]
    IncompleteIndex(String),
}

/// Which numbering domain the answer is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FreeIdsMode {
    /// Object IDs for one kind.
    Object,
    /// Per-kind object ID summary.
    Summary,
    /// Table field numbers.
    Field,
    /// Enum value ordinals.
    Value,
}

/// Per-kind row of the summary answer, with the numbers a query for that kind
/// gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KindUsage {
    pub kind: String,
    /// Numbers this kind uses inside the declared ranges, an overlap counted once.
    pub used: i64,
    /// Numbers inside the declared ranges this kind can still use.
    pub free: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_free: Option<i64>,
    /// This kind's use of each declared range, in the order `app.json` gives.
    pub ranges: Vec<RangeUsage>,
}

/// The answer. Every optional field is omitted when empty, so a typical
/// response is a few hundred bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreeIdsReport {
    pub mode: FreeIdsMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Member modes: the object the numbers belong to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// Member modes on an extension: the base object whose numbering is shared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_object: Option<String>,
    /// The declared `app.json` ranges, with their use in every mode but the
    /// summary, where it is in `kinds`. Omitted in the
    /// modes that are not constrained by `idRanges` (a base table's own fields,
    /// a base enum's own ordinals).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<RangeUsage>,
    /// Summary mode only: one row per object kind that has a used ID.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<KindUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_free: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub free: Vec<i64>,
    /// Object mode: numbers the kind uses inside the ranges. Member modes:
    /// numbers the table or enum uses. Summary: the `used` counts of `kinds`
    /// added up, so a number used by a table and by a page counts twice.
    pub used_count: i64,
    /// Numbers inside the ranges that are still free, in the modes that
    /// allocate from them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_count: Option<i64>,
    /// Objects whose numbers were counted as used. Names the other extensions
    /// an extension must not collide with.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Only when the caller asked with `include_used`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used: Vec<i64>,
    /// `true` when fewer than `count` numbers were available.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

const NO_RANGES_WARNING: &str =
    "app.json declares no idRanges, so no ID can be checked against a range; \
     add an idRanges entry to app.json";

/// Describe the declared ranges for an error message: `50000-50099, 60000-60010`.
fn describe_ranges(ranges: &[IdRange]) -> String {
    ranges
        .iter()
        .map(|range| format!("{}-{}", range.from, range.to))
        .collect::<Vec<_>>()
        .join(", ")
}

/// No number is available. An empty range set and a full range set are
/// different problems, and the fix differs, so they get different messages.
fn exhausted(domain: &str, ranges: &[IdRange]) -> FreeIdsError {
    if ranges.is_empty() {
        return FreeIdsError::Exhausted(format!(
            "app.json declares no idRanges, so no {domain} can be allocated; \
             add an idRanges entry to app.json"
        ));
    }
    FreeIdsError::Exhausted(format!(
        "no free {domain} left in the declared app.json idRanges ({}); \
         widen idRanges in app.json or reuse the number of a removed object",
        describe_ranges(ranges)
    ))
}

// Keep namespace metadata private to the live query. Callers of allocate
// can still supply plain records without a source index.
#[derive(Default)]
struct Scope {
    namespace: String,
    target: Option<String>,
    target_app: Option<String>,
}

type Member<'a> = (&'a ObjectRecord, &'a Scope);

/// Build the report from an already-collected object set.
///
/// Split from [`free_ids`] so the whole decision is unit-testable without a
/// `Workspace`, a filesystem or a package index.
pub fn allocate(
    objects: &[ObjectRecord],
    ranges: &[IdRange],
    query: &FreeIdsQuery,
) -> Result<FreeIdsReport, FreeIdsError> {
    allocate_scoped(objects, &[], ranges, query)
}

fn allocate_scoped(
    objects: &[ObjectRecord],
    scopes: &[Scope],
    ranges: &[IdRange],
    query: &FreeIdsQuery,
) -> Result<FreeIdsReport, FreeIdsError> {
    let ranges = &valid_ranges(ranges);
    let count = query.count.clamp(1, MAX_COUNT);
    let mut warnings = Vec::new();
    if ranges.is_empty() {
        warnings.push(NO_RANGES_WARNING.to_string());
    }

    match &query.object {
        Some(name) => {
            debug_assert!(scopes.is_empty() || scopes.len() == objects.len());
            let unknown = Scope::default();
            let members: Vec<_> = objects
                .iter()
                .enumerate()
                .map(|(i, object)| (object, scopes.get(i).unwrap_or(&unknown)))
                .collect();
            allocate_members(&members, ranges, name, query, count, warnings)
        }
        None => match query.kind {
            Some(kind) => allocate_object_ids(objects, ranges, kind, count, query, warnings),
            None => Ok(summarize(objects, ranges, warnings)),
        },
    }
}

fn allocate_object_ids(
    objects: &[ObjectRecord],
    ranges: &[IdRange],
    kind: ObjectKind,
    count: usize,
    query: &FreeIdsQuery,
    warnings: Vec<String>,
) -> Result<FreeIdsReport, FreeIdsError> {
    if !kind.requires_numeric_id() {
        return Err(FreeIdsError::NameScopedKind { kind });
    }
    let used: BTreeSet<i64> = objects
        .iter()
        .filter(|object| object.kind == kind)
        .map(|object| object.id)
        .collect();
    let usage = range_usage(ranges, &used);
    let free = free_in_ranges(ranges, &used, count);
    if free.is_empty() {
        return Err(exhausted(&format!("{} ID", kind.al_keyword()), ranges));
    }
    let in_range_used: BTreeSet<i64> = used
        .iter()
        .copied()
        .filter(|id| ranges.iter().any(|range| range.contains(*id)))
        .collect();
    Ok(FreeIdsReport {
        mode: FreeIdsMode::Object,
        kind: Some(kind.al_keyword().to_string()),
        object: None,
        base_object: None,
        ranges: usage.clone(),
        kinds: Vec::new(),
        next_free: free.first().copied(),
        free: free.clone(),
        used_count: in_range_used.len() as i64,
        free_count: Some(free_count_in(ranges, &used)),
        sources: Vec::new(),
        used: if query.include_used {
            in_range_used.into_iter().collect()
        } else {
            Vec::new()
        },
        truncated: free.len() < count,
        warnings,
    })
}

fn summarize(objects: &[ObjectRecord], ranges: &[IdRange], warnings: Vec<String>) -> FreeIdsReport {
    let mut per_kind: BTreeMap<&'static str, BTreeSet<i64>> = BTreeMap::new();
    for object in objects {
        if object.kind.requires_numeric_id() {
            per_kind
                .entry(object.kind.al_keyword())
                .or_default()
                .insert(object.id);
        }
    }
    let capacity = total_capacity(ranges);
    let mut kinds = Vec::new();
    let mut total_used = 0;
    for (keyword, used) in &per_kind {
        let in_range = used
            .iter()
            .filter(|id| ranges.iter().any(|range| range.contains(**id)))
            .count() as i64;
        if in_range == 0 {
            continue;
        }
        total_used += in_range;
        kinds.push(KindUsage {
            kind: (*keyword).to_string(),
            used: in_range,
            free: (capacity - in_range).max(0),
            next_free: free_in_ranges(ranges, used, 1).first().copied(),
            ranges: range_usage(ranges, used),
        });
    }
    FreeIdsReport {
        mode: FreeIdsMode::Summary,
        kind: None,
        object: None,
        base_object: None,
        ranges: ranges
            .iter()
            .map(|range| RangeUsage {
                from: range.from,
                to: range.to,
                capacity: range.capacity(),
                used: None,
                free: None,
            })
            .collect(),
        kinds,
        next_free: None,
        free: Vec::new(),
        used_count: total_used,
        free_count: None,
        sources: Vec::new(),
        used: Vec::new(),
        truncated: false,
        warnings,
    }
}

/// Resolve the named object, then allocate a field number or an enum ordinal.
fn allocate_members(
    objects: &[Member<'_>],
    ranges: &[IdRange],
    name: &str,
    query: &FreeIdsQuery,
    count: usize,
    mut warnings: Vec<String>,
) -> Result<FreeIdsReport, FreeIdsError> {
    let (target, scope) = resolve_object(objects, name, query.kind)?;

    // A base object owns its numbering space only when it is this app's own.
    // A table or enum from a dependency gets new members through an
    // extension, whose numbers must lie in this app's `idRanges`: asking for
    // Customer's free fields in a per-tenant extension answered 13.
    let (mode, base_name, constrained) = match target.kind {
        ObjectKind::Table => (
            FreeIdsMode::Field,
            target.name.clone(),
            !target.is_workspace(),
        ),
        ObjectKind::TableExtension => (
            FreeIdsMode::Field,
            target
                .extends
                .clone()
                .unwrap_or_else(|| target.name.clone()),
            true,
        ),
        ObjectKind::Enum => (
            FreeIdsMode::Value,
            target.name.clone(),
            !target.is_workspace(),
        ),
        ObjectKind::EnumExtension => (
            FreeIdsMode::Value,
            target
                .extends
                .clone()
                .unwrap_or_else(|| target.name.clone()),
            true,
        ),
        kind => {
            return Err(FreeIdsError::UnsupportedObjectKind {
                object: target.name.clone(),
                kind,
            });
        }
    };

    // Every object that shares this numbering space: the base object itself and
    // every extension of it, wherever it is visible from.
    let (base_kind, extension_kind) = match mode {
        FreeIdsMode::Field => (ObjectKind::Table, ObjectKind::TableExtension),
        _ => (ObjectKind::Enum, ObjectKind::EnumExtension),
    };
    let namespace = if target.kind == base_kind {
        Some(scope.namespace.as_str())
    } else {
        scope.target.as_deref()
    };
    // An unresolved target can still collide. Exclude only proven namesakes.
    let contributors: Vec<_> = objects
        .iter()
        .copied()
        .filter_map(|(object, scope)| {
            let other = if object.kind == base_kind && object.name.is_identifier(&base_name) {
                Some(scope.namespace.as_str())
            } else if object.kind == extension_kind
                && object
                    .extends
                    .as_deref()
                    .is_some_and(|name| name.is_identifier(&base_name))
            {
                scope.target.as_deref()
            } else {
                return None;
            };
            namespace
                .zip(other)
                .is_none_or(|(a, b)| a.is_identifier(b))
                .then_some(object)
        })
        .collect();

    let used: BTreeSet<i64> = contributors
        .iter()
        .flat_map(|object| object.members.iter().map(|(number, _)| *number))
        .collect();

    let domain = if mode == FreeIdsMode::Field {
        "field number"
    } else {
        "enum value ordinal"
    };

    let (free, usage, free_count) = if constrained {
        let usage = range_usage(ranges, &used);
        let free = free_in_ranges(ranges, &used, count);
        if free.is_empty() {
            return Err(exhausted(domain, ranges));
        }
        let free_count = free_count_in(ranges, &used);
        (free, usage, Some(free_count))
    } else {
        // A base object owns its whole numbering space; `idRanges` does not
        // apply. Field numbers start at 1, enum ordinals at 0.
        let first = if mode == FreeIdsMode::Field { 1 } else { 0 };
        let mut free = Vec::with_capacity(count);
        let mut candidate = first;
        while free.len() < count {
            if !used.contains(&candidate) {
                free.push(candidate);
            }
            candidate += 1;
        }
        (free, Vec::new(), None)
    };

    if constrained
        && !base_name.is_identifier(&target.name)
        && !contributors.iter().any(|object| object.kind == base_kind)
    {
        warnings.push(format!(
            "base {} '{base_name}' is not visible in the workspace or any loaded package, \
             so its own numbers could not be checked",
            base_kind.al_keyword()
        ));
    }

    // Display labels can coincide even when the member sets differ.
    let mut sources: Vec<String> = contributors
        .iter()
        .map(|object| object.source_label())
        .collect();

    sources.sort();
    sources.dedup();

    Ok(FreeIdsReport {
        mode,
        kind: Some(target.kind.al_keyword().to_string()),
        object: Some(target.name.clone()),
        base_object: (base_name != target.name).then(|| base_name.clone()),
        ranges: usage,
        kinds: Vec::new(),
        next_free: free.first().copied(),
        free: free.clone(),
        used_count: used.len() as i64,
        free_count,
        sources,
        used: if query.include_used {
            used.into_iter().collect()
        } else {
            Vec::new()
        },
        truncated: free.len() < count,
        warnings,
    })
}

fn qualified_name(name: &str) -> Option<(&str, &str)> {
    let short = al_syntax::name_without_namespace(name);
    let namespace = name.trim().strip_suffix(short)?.strip_suffix('.')?;
    Some((namespace, short))
}

fn resolve_object<'a>(
    objects: &[Member<'a>],
    name: &str,
    kind: Option<ObjectKind>,
) -> Result<Member<'a>, FreeIdsError> {
    let find = |short: &str, namespace: Option<&str>| {
        objects
            .iter()
            .copied()
            .filter(|(object, scope)| {
                object.name.is_identifier(short)
                    && kind.is_none_or(|kind| object.kind == kind)
                    && namespace.is_none_or(|ns| ns.is_identifier(&scope.namespace))
            })
            .collect::<Vec<_>>()
    };
    // A literal dot in a decoded name takes precedence over qualification.
    let mut matches = find(name, None);
    if matches.is_empty() && name.starts_with('"') {
        matches = find(&al_syntax::clean_identifier(name), None);
    }
    if matches.is_empty() {
        if let Some((ns, short)) = qualified_name(name) {
            matches = find(&al_syntax::clean_identifier(short), Some(ns));
        }
    }
    match matches.as_slice() {
        [] => Err(FreeIdsError::ObjectNotFound {
            object: name.to_string(),
        }),
        [only] => Ok(*only),
        many => {
            // Several kinds share the name. Prefer a workspace declaration when
            // exactly one exists; otherwise ask the caller to disambiguate.
            let workspace: Vec<_> = many
                .iter()
                .copied()
                .filter(|(object, _)| object.is_workspace())
                .collect();
            if let [only] = workspace.as_slice() {
                return Ok(*only);
            }
            let mut kinds: Vec<&str> = many
                .iter()
                .map(|(object, _)| object.kind.al_keyword())
                .collect();
            kinds.sort_unstable();
            kinds.dedup();
            // Equal extension names need not allocate in the same base.
            let (first, scope) = many[0];
            if kinds.len() == 1
                && many.iter().all(|(other, other_scope)| {
                    scope.namespace.is_identifier(&other_scope.namespace)
                        && first.extends.as_deref().map(IdentifierText::identifier_key)
                            == other.extends.as_deref().map(IdentifierText::identifier_key)
                        && scope.target.as_deref().map(IdentifierText::identifier_key)
                            == other_scope
                                .target
                                .as_deref()
                                .map(IdentifierText::identifier_key)
                        && scope.target_app == other_scope.target_app
                })
            {
                return Ok(many[0]);
            }
            Err(FreeIdsError::AmbiguousObject {
                object: name.to_string(),
                kinds: kinds.join(", "),
            })
        }
    }
}

/// Read `idRanges`, or the older single `idRange`, out of `<root>/app.json`.
pub fn id_ranges(root: &Path) -> Result<Vec<IdRange>, FreeIdsError> {
    crate::queries::native_check::id_ranges_from_app_json(root)
        .map(|ranges| {
            ranges
                .into_iter()
                .map(|(from, to)| IdRange { from, to })
                .collect()
        })
        .map_err(FreeIdsError::Manifest)
}

/// Answer a free-ID question against a live workspace.
pub fn free_ids(
    workspace: &Workspace,
    project_root: Option<&Path>,
    query: &FreeIdsQuery,
) -> Result<FreeIdsReport, FreeIdsError> {
    let root = project_root.ok_or(FreeIdsError::NoProject)?;
    let ranges = valid_ranges(&id_ranges(root)?);
    if let Some(warning) = incomplete_index_warning(&workspace.file_index.gaps()) {
        return Err(FreeIdsError::IncompleteIndex(warning));
    }
    let (objects, scopes) = collect_objects(workspace, &ranges, query.object.is_some());
    allocate_scoped(&objects, &scopes, &ranges, query)
}

/// SymbolReference normally stores a decoded name. Keep literal dots when
/// a matching base exists, and decode a quoted or qualified reference once.
fn package_target(
    workspace: &Workspace,
    entry: &al_symbols::SymbolEntry,
    raw: &str,
) -> (String, Option<String>) {
    let name = al_syntax::clean_identifier(raw);
    if entry.extends_app_id.is_none() && !raw.contains('.') {
        return (name, None);
    }
    let candidate = |base: &al_symbols::SymbolEntry| {
        !base.synthetic && Some(base.kind) == entry.kind.base_kind()
    };
    let mut bases: Vec<_> = workspace
        .symbols
        .get_by_name(raw)
        .into_iter()
        .filter(|base| candidate(base))
        .collect();
    // Composition checks the app ID. Even a single literal "Red.Job"
    // must not shadow Red.Job in the app named by TargetObject.
    if entry.extends_app_id.is_some() && (bases.len() > 1 || raw.contains('.')) {
        // Call-graph warm-up adds workspace copies with no app ID.
        // Composition accepts unknown IDs, so a workspace literal cannot
        // prove ownership of an app-qualified dotted target.
        bases.retain(|base| {
            if raw.contains('.')
                && al_symbols::source_availability::is_workspace_package(&base.package)
            {
                return false;
            }
            workspace
                .symbols
                .get_composed_for_entry(base)
                .is_some_and(|view| {
                    view.extensions
                        .iter()
                        .any(|extension| std::ptr::eq(extension.as_ref(), entry))
                })
        });
        if let [base] = bases.as_slice() {
            return (name, Some(base.namespace.clone()));
        }
    }
    if bases.is_empty() {
        if let Some((ns, short)) = qualified_name(raw) {
            let short_name = al_syntax::clean_identifier(short);
            // With no visible base, a decoded dotted name still has to
            // collide with other extensions of that same literal target.
            if short.starts_with('"')
                || workspace
                    .symbols
                    .get_by_name(&short_name)
                    .iter()
                    .any(|base| candidate(base) && base.namespace.is_identifier(ns))
            {
                return (short_name, Some(ns.to_owned()));
            }
        }
    }
    (name, None)
}

/// Every object the allocator must avoid: the whole workspace, plus the package
/// objects that sit inside the declared ranges or share a base object with a
/// workspace extension.
///
/// Package objects outside the ranges are dropped on purpose. A Base
/// Application table at ID 18 can never collide with an allocation inside
/// 50000-50099, and keeping 12,000 of them would make every call slow for no
/// answer. Table and enum extensions are kept regardless of their own ID,
/// because their *fields* compete for the same numbers as ours.
fn collect_objects(
    workspace: &Workspace,
    ranges: &[IdRange],
    with_scopes: bool,
) -> (Vec<ObjectRecord>, Vec<Scope>) {
    let (mut objects, mut scopes) = workspace_objects(workspace, with_scopes);
    let in_range = |id: i64| ranges.iter().any(|range| range.contains(id));
    for entry in workspace.symbols.all_entries() {
        // Workspace objects come from the file index above; the symbol index
        // holds them too, under a pseudo-package, and counting both listed
        // every workspace extension twice in `sources`.
        if entry.synthetic || al_symbols::source_availability::is_workspace_package(&entry.package)
        {
            continue;
        }
        let id = i64::from(entry.id);
        let shares_member_space = matches!(
            entry.kind,
            ObjectKind::Table
                | ObjectKind::TableExtension
                | ObjectKind::Enum
                | ObjectKind::EnumExtension
        );
        if !in_range(id) && !shares_member_space {
            continue;
        }
        let members = match entry.kind {
            ObjectKind::Table | ObjectKind::TableExtension => entry
                .fields
                .iter()
                .map(|field| (i64::from(field.id), field.name.clone()))
                .collect(),
            ObjectKind::Enum | ObjectKind::EnumExtension => entry
                .enum_values
                .iter()
                .map(|value| (i64::from(value.ordinal), value.name.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let extends = if with_scopes {
            let (extends, target) = entry
                .extends
                .as_deref()
                .map(|raw| package_target(workspace, &entry, raw))
                .unzip();
            scopes.push(Scope {
                namespace: entry.namespace.clone(),
                target: target.flatten(),
                target_app: entry.extends_app_id.clone(),
            });
            extends
        } else {
            entry.extends.clone()
        };
        objects.push(ObjectRecord {
            kind: entry.kind,
            id,
            name: entry.name.clone(),
            extends,
            members,
            package: entry.package.clone(),
        });
    }
    (objects, scopes)
}

/// Every object declared in the workspace, including the second and later
/// declarations in a multi-object file.
fn workspace_objects(workspace: &Workspace, with_scopes: bool) -> (Vec<ObjectRecord>, Vec<Scope>) {
    let mut scopes = Vec::new();
    let mut objects = Vec::new();
    // The iterator holds a shard of the map, so the work runs after it.
    let rows: Vec<_> = workspace
        .file_index
        .object_infos
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect();
    for (path, infos) in rows {
        let Some(parsed) = workspace.file_index.cached_parse_entry(&path) else {
            continue;
        };
        let (text, tree) = (parsed.0.as_str(), &parsed.1);
        let source = text.as_bytes();
        let symbols = if with_scopes {
            workspace.file_index.cached_symbol_entry(&path)
        } else {
            None
        };
        let symbols = symbols.as_deref().map(Vec::as_slice).unwrap_or_default();
        let namespace = declared_namespace(symbols).unwrap_or_default();
        for info in &infos {
            let Ok(kind) = info.kind.parse::<ObjectKind>() else {
                continue;
            };
            let id = match kind.normalize_declaration_id(info.id) {
                Ok(id) => i64::from(id),
                Err(_) => continue,
            };
            let node = object_node_at(tree, info.range.start_byte);
            let header = node.and_then(|node| al_syntax::extension_target(node, source));
            let extends = header
                .as_ref()
                .and_then(|target| al_syntax::clean_identifier_text(target.name));
            if with_scopes {
                let target = header.and_then(|header| {
                    if !header.namespace.is_empty() {
                        return Some(header.namespace);
                    }
                    let keyword = match kind {
                        ObjectKind::TableExtension => "record",
                        ObjectKind::EnumExtension => "enum",
                        _ => return None,
                    };
                    object_namespace(workspace, symbols, extends.as_deref()?, keyword)
                        .map(str::to_owned)
                });
                scopes.push(Scope {
                    namespace: namespace.to_owned(),
                    target,
                    target_app: None,
                });
            }
            let members = node
                .map(|node| member_numbers(node, source, kind))
                .unwrap_or_default();
            objects.push(ObjectRecord {
                kind,
                id,
                name: info.name.clone(),
                extends,
                members,
                package: String::new(),
            });
        }
    }
    (objects, scopes)
}

/// The `object_declaration` node that starts at `start_byte`, or the root when
/// the grammar exposed the object type directly (single-object fallback).
fn object_node_at(tree: &tree_sitter::Tree, start_byte: usize) -> Option<tree_sitter::Node<'_>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.start_byte() == start_byte {
            return Some(child);
        }
    }
    Some(root)
}

/// `(number, name)` for one object's table fields or enum values.
fn member_numbers(
    object: tree_sitter::Node<'_>,
    source: &[u8],
    kind: ObjectKind,
) -> Vec<(i64, String)> {
    let want_field = matches!(kind, ObjectKind::Table | ObjectKind::TableExtension);
    let want_value = matches!(kind, ObjectKind::Enum | ObjectKind::EnumExtension);
    if !want_field && !want_value {
        return Vec::new();
    }
    let mut members = Vec::new();
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "object_section" => {
                let keyword = section_keyword(node, source);
                let is = |want: &str| {
                    keyword
                        .as_deref()
                        .is_some_and(|keyword| keyword.eq_ignore_ascii_case(want))
                };
                if (want_field && is("field")) || (want_value && is("value")) {
                    if let Some(member) = member_from_parens(node, source) {
                        members.push(member);
                    }
                }
            }
            "enum_value_declaration" if want_value => {
                if let Some(member) = enum_value_member(node, source) {
                    members.push(member);
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    // The walk is stack-driven, so document order is not preserved. Sort so the
    // record is deterministic whatever the traversal did.
    members.sort_unstable();
    members
}

fn section_keyword(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    if let Some(keyword) = node.child_by_field_name("keyword") {
        return keyword.utf8_text(source).ok().map(str::to_string);
    }
    let mut cursor = node.walk();
    let keyword = node
        .children(&mut cursor)
        .find(|child| {
            matches!(
                child.kind(),
                "keyword" | "metadata_keyword" | "control_keyword"
            )
        })
        .and_then(|child| child.utf8_text(source).ok())
        .map(str::to_string);
    keyword
}

/// `field(ID; "Name"; Type)` and `value(N; "Name")` share one shape: the first
/// integer is the number, the first identifier after the semicolon is the name.
fn member_from_parens(section: tree_sitter::Node<'_>, source: &[u8]) -> Option<(i64, String)> {
    let mut section_cursor = section.walk();
    let parens = section
        .children(&mut section_cursor)
        .find(|child| child.kind() == "parenthesized_block")?;
    let mut number: Option<i64> = None;
    let mut name: Option<String> = None;
    let mut past_semicolon = false;
    let mut cursor = parens.walk();
    for child in parens.children(&mut cursor) {
        match child.kind() {
            "integer" if number.is_none() => {
                number = child
                    .utf8_text(source)
                    .ok()
                    .and_then(|text| text.trim().parse::<i64>().ok());
            }
            "semicolon" => past_semicolon = true,
            "identifier" | "quoted_identifier" | "string" | "name" | "name_or_keyword"
                if past_semicolon && name.is_none() =>
            {
                if let Ok(text) = child.utf8_text(source) {
                    let trimmed = text.unquote_identifier().into_owned();
                    if !trimmed.is_empty() {
                        name = Some(trimmed);
                    }
                }
            }
            _ => {}
        }
    }
    Some((number?, name?))
}

fn enum_value_member(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<(i64, String)> {
    let ordinal = node
        .child_by_field_name("id")
        .and_then(|node| node.utf8_text(source).ok())
        .and_then(|text| text.trim().parse::<i64>().ok())?;
    let name = node
        .child_by_field_name("name")
        .and_then(|node| node.utf8_text(source).ok())
        .map(|text| text.unquote_identifier().into_owned())
        .filter(|name| !name.is_empty())?;
    Some((ordinal, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(pairs: &[(i64, i64)]) -> Vec<IdRange> {
        pairs
            .iter()
            .map(|&(from, to)| IdRange { from, to })
            .collect()
    }

    fn used(ids: &[i64]) -> BTreeSet<i64> {
        ids.iter().copied().collect()
    }

    fn object(kind: ObjectKind, id: i64, name: &str) -> ObjectRecord {
        ObjectRecord {
            kind,
            id,
            name: name.to_string(),
            extends: None,
            members: Vec::new(),
            package: String::new(),
        }
    }

    fn extension(
        kind: ObjectKind,
        id: i64,
        name: &str,
        extends: &str,
        members: &[(i64, &str)],
    ) -> ObjectRecord {
        ObjectRecord {
            kind,
            id,
            name: name.to_string(),
            extends: Some(extends.to_string()),
            members: members
                .iter()
                .map(|(number, name)| (*number, (*name).to_string()))
                .collect(),
            package: String::new(),
        }
    }

    fn query(kind: Option<ObjectKind>, count: usize) -> FreeIdsQuery {
        FreeIdsQuery {
            kind,
            object: None,
            count,
            include_used: false,
        }
    }

    #[test]
    fn first_free_id_is_the_first_gap_not_the_maximum_plus_one() {
        let free = free_in_ranges(&ranges(&[(50000, 50099)]), &used(&[50000, 50002]), 3);
        assert_eq!(free, vec![50001, 50003, 50004]);
    }

    #[test]
    fn an_empty_range_set_yields_nothing() {
        assert!(free_in_ranges(&[], &used(&[]), 5).is_empty());
    }

    #[test]
    fn ranges_are_walked_in_ascending_order_whatever_app_json_declares() {
        let free = free_in_ranges(
            &ranges(&[(60000, 60001), (50000, 50001)]),
            &used(&[50000]),
            3,
        );
        assert_eq!(free, vec![50001, 60000, 60001]);
    }

    #[test]
    fn overlapping_ranges_never_hand_out_the_same_id_twice() {
        let free = free_in_ranges(&ranges(&[(50000, 50002), (50001, 50003)]), &used(&[]), 9);
        assert_eq!(free, vec![50000, 50001, 50002, 50003]);
        assert_eq!(
            total_capacity(&ranges(&[(50000, 50002), (50001, 50003)])),
            4
        );
    }

    #[test]
    fn a_reversed_range_is_ignored_rather_than_looping() {
        assert!(free_in_ranges(&ranges(&[(50099, 50000)]), &used(&[]), 1).is_empty());
    }

    #[test]
    fn overlapping_ranges_are_counted_once() {
        let report = allocate(
            &[],
            &ranges(&[(50100, 50149), (50120, 50199)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        assert_eq!(report.free_count, Some(100));
    }

    #[test]
    fn inverted_range_is_ignored() {
        let report = allocate(
            &[],
            &ranges(&[(50200, 50100), (50100, 50109)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        assert_eq!(report.free_count, Some(10));
        assert_eq!(
            report.ranges,
            vec![RangeUsage {
                from: 50100,
                to: 50109,
                capacity: 10,
                used: Some(0),
                free: Some(10)
            }]
        );
    }

    #[test]
    fn range_usage_counts_each_range_separately() {
        let usage = range_usage(
            &ranges(&[(50000, 50009), (60000, 60004)]),
            &used(&[50000, 50001, 60000, 70000]),
        );
        assert_eq!(
            usage,
            vec![
                RangeUsage {
                    from: 50000,
                    to: 50009,
                    capacity: 10,
                    used: Some(2),
                    free: Some(8)
                },
                RangeUsage {
                    from: 60000,
                    to: 60004,
                    capacity: 5,
                    used: Some(1),
                    free: Some(4)
                },
            ]
        );
    }

    #[test]
    fn object_ids_are_allocated_per_kind() {
        let objects = vec![
            object(ObjectKind::Table, 50000, "Customer Ext Data"),
            object(ObjectKind::Page, 50000, "Customer Ext Card"),
            object(ObjectKind::Table, 50001, "Vendor Ext Data"),
        ];
        let report = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        assert_eq!(report.next_free, Some(50002));
        assert_eq!(report.used_count, 2);

        let page = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Page), 1),
        )
        .unwrap();
        assert_eq!(page.next_free, Some(50001));
    }

    #[test]
    fn a_package_object_inside_the_range_is_taken() {
        let mut package = object(ObjectKind::Codeunit, 50000, "Partner Helper");
        package.package = "Partner App".to_string();
        let report = allocate(
            &[package],
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Codeunit), 1),
        )
        .unwrap();
        assert_eq!(report.next_free, Some(50001));
    }

    #[test]
    fn several_ids_at_once_cross_a_range_boundary() {
        let report = allocate(
            &[object(ObjectKind::Codeunit, 50000, "A")],
            &ranges(&[(50000, 50001), (60000, 60002)]),
            &query(Some(ObjectKind::Codeunit), 3),
        )
        .unwrap();
        assert_eq!(report.free, vec![50001, 60000, 60001]);
        assert!(!report.truncated);
    }

    #[test]
    fn an_exhausted_range_errors_and_names_the_range() {
        let objects: Vec<ObjectRecord> = (50000..=50002)
            .map(|id| object(ObjectKind::Table, id, &format!("T{id}")))
            .collect();
        let error = allocate(
            &objects,
            &ranges(&[(50000, 50002)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("50000-50002"), "{message}");
        assert!(message.contains("table ID"), "{message}");
    }

    #[test]
    fn asking_for_more_than_is_left_returns_what_is_left_and_says_so() {
        let report = allocate(
            &[object(ObjectKind::Table, 50000, "T")],
            &ranges(&[(50000, 50002)]),
            &query(Some(ObjectKind::Table), 10),
        )
        .unwrap();
        assert_eq!(report.free, vec![50001, 50002]);
        assert!(report.truncated);
    }

    #[test]
    fn a_missing_id_range_set_warns_rather_than_guessing() {
        let error = allocate(&[], &[], &query(Some(ObjectKind::Table), 1)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("declares no idRanges"), "{message}");
        assert!(
            !message.contains("widen"),
            "nothing to widen when nothing is declared: {message}"
        );

        let summary = allocate(&[], &[], &query(None, 1)).unwrap();
        assert_eq!(summary.warnings, vec![NO_RANGES_WARNING.to_string()]);
    }

    #[test]
    fn a_name_scoped_kind_has_no_id_to_allocate() {
        let error = allocate(
            &[],
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Interface), 1),
        )
        .unwrap_err();
        assert!(matches!(error, FreeIdsError::NameScopedKind { .. }));
    }

    #[test]
    fn the_summary_reports_one_row_per_kind_in_use() {
        let objects = vec![
            object(ObjectKind::Table, 50000, "A"),
            object(ObjectKind::Table, 50001, "B"),
            object(ObjectKind::Page, 50000, "C"),
            object(ObjectKind::Interface, 0, "IThing"),
        ];
        let report = allocate(&objects, &ranges(&[(50000, 50099)]), &query(None, 1)).unwrap();
        assert_eq!(report.mode, FreeIdsMode::Summary);
        assert_eq!(report.kinds.len(), 2);
        let table = report.kinds.iter().find(|row| row.kind == "table").unwrap();
        assert_eq!(table.used, 2);
        assert_eq!(table.next_free, Some(50002));
        assert_eq!(report.used_count, 3);
    }

    /// The summary carries per kind what a query for that kind answers, and no
    /// used count for a range as a whole: table 50000 and page 50000 are two
    /// objects on one number.
    #[test]
    fn the_summary_agrees_with_the_query_for_each_kind() {
        let mut objects = vec![
            object(ObjectKind::Table, 50000, "Shared Table"),
            object(ObjectKind::Page, 50000, "Shared Page"),
            object(ObjectKind::Page, 50002, "Page After A Hole"),
            object(ObjectKind::Page, 60001, "Page In The Second Range"),
            object(ObjectKind::Page, 70000, "Page Outside"),
        ];
        for id in (50000..=50003).chain(60000..=60001) {
            objects.push(object(ObjectKind::Codeunit, id, &format!("C{id}")));
        }
        let ranges = ranges(&[(60000, 60001), (50000, 50003)]);
        let summary = allocate(&objects, &ranges, &query(None, 1)).unwrap();

        let declared: Vec<_> = summary
            .ranges
            .iter()
            .map(|range| (range.from, range.to, range.capacity, range.used, range.free))
            .collect();
        assert_eq!(
            declared,
            vec![(60000, 60001, 2, None, None), (50000, 50003, 4, None, None)]
        );
        assert_eq!(summary.used_count, 1 + 3 + 6);

        for kind in [ObjectKind::Table, ObjectKind::Page] {
            let row = summary
                .kinds
                .iter()
                .find(|row| row.kind == kind.al_keyword())
                .unwrap();
            let own = allocate(&objects, &ranges, &query(Some(kind), 1)).unwrap();
            assert_eq!(row.ranges, own.ranges, "{kind}");
            assert_eq!(row.used, own.used_count, "{kind}");
            assert_eq!(Some(row.free), own.free_count, "{kind}");
            assert_eq!(row.next_free, own.next_free, "{kind}");
        }
        let full = summary
            .kinds
            .iter()
            .find(|row| row.kind == "codeunit")
            .unwrap();
        assert_eq!((full.used, full.free, full.next_free), (6, 0, None));
        assert!(full.ranges.iter().all(|range| range.free == Some(0)));
        assert!(allocate(&objects, &ranges, &query(Some(ObjectKind::Codeunit), 1)).is_err());
    }

    #[test]
    fn a_base_tables_own_fields_start_at_one_and_ignore_id_ranges() {
        let mut table = object(ObjectKind::Table, 50000, "Work Order");
        table.members = vec![(1, "No.".into()), (2, "Description".into())];
        let report = allocate(
            &[table],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Work Order".to_string()),
                count: 2,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.mode, FreeIdsMode::Field);
        assert_eq!(report.free, vec![3, 4]);
        assert!(report.ranges.is_empty(), "a base table is not range-bound");
    }

    #[test]
    fn a_dependency_table_takes_new_fields_from_the_apps_id_ranges() {
        let mut base = object(ObjectKind::Table, 18, "Customer");
        base.members = vec![(1, "No.".into()), (2, "Name".into())];
        base.package = "Base Application".to_string();
        let ours = extension(
            ObjectKind::TableExtension,
            50100,
            "Cust Ext",
            "Customer",
            &[(50100, "Loyalty Tier")],
        );
        let report = allocate(
            &[base, ours],
            &ranges(&[(50100, 50149)]),
            &FreeIdsQuery {
                object: Some("Customer".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.next_free, Some(50101));
        assert!(!report.ranges.is_empty(), "the answer is range-bound");
    }

    #[test]
    fn a_table_extension_allocates_inside_id_ranges() {
        let mut base = object(ObjectKind::Table, 18, "Customer");
        base.members = vec![(1, "No.".into())];
        base.package = "Base Application".to_string();
        let ours = extension(
            ObjectKind::TableExtension,
            50000,
            "Customer Ext",
            "Customer",
            &[(50000, "Our Field")],
        );
        let report = allocate(
            &[base, ours],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Customer Ext".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.next_free, Some(50001));
        assert_eq!(report.base_object.as_deref(), Some("Customer"));
    }

    #[test]
    fn another_extension_of_the_same_base_table_blocks_its_field_numbers() {
        let mut base = object(ObjectKind::Table, 18, "Customer");
        base.members = vec![(1, "No.".into())];
        base.package = "Base Application".to_string();
        let ours = extension(
            ObjectKind::TableExtension,
            50000,
            "Customer Ext",
            "Customer",
            &[(50000, "Our Field")],
        );
        let mut theirs = extension(
            ObjectKind::TableExtension,
            70000,
            "Partner Customer Ext",
            "customer",
            &[(50001, "Their Field"), (50002, "Their Other Field")],
        );
        theirs.package = "Partner App".to_string();

        let report = allocate(
            &[base, ours, theirs],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Customer Ext".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            report.next_free,
            Some(50003),
            "a package extension of the same base table must block its numbers"
        );
        assert!(
            report
                .sources
                .iter()
                .any(|source| source.contains("Partner App")),
            "the colliding extension must be named: {:?}",
            report.sources
        );
    }

    #[test]
    fn an_enum_extension_allocates_ordinals_inside_id_ranges() {
        let mut base = object(ObjectKind::Enum, 50130, "Work Order Status");
        base.members = vec![(0, "Open".into()), (1, "Released".into())];
        let ours = extension(
            ObjectKind::EnumExtension,
            50000,
            "Work Order Status Ext",
            "Work Order Status",
            &[(50000, "Parked")],
        );
        let report = allocate(
            &[base, ours],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Work Order Status Ext".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.mode, FreeIdsMode::Value);
        assert_eq!(report.next_free, Some(50001));
    }

    #[test]
    fn a_base_enums_own_ordinals_start_at_zero() {
        let mut base = object(ObjectKind::Enum, 50130, "Work Order Status");
        base.members = vec![(0, "Open".into()), (2, "Closed".into())];
        let report = allocate(
            &[base],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Work Order Status".to_string()),
                count: 2,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.free, vec![1, 3]);
    }

    #[test]
    fn an_exhausted_field_range_errors_and_names_the_range() {
        let ours = extension(
            ObjectKind::TableExtension,
            50000,
            "Customer Ext",
            "Customer",
            &[(50000, "A"), (50001, "B")],
        );
        let error = allocate(
            &[ours],
            &ranges(&[(50000, 50001)]),
            &FreeIdsQuery {
                object: Some("Customer Ext".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("50000-50001"), "{message}");
        assert!(message.contains("field number"), "{message}");
    }

    #[test]
    fn an_unknown_object_says_so_instead_of_returning_one() {
        let error = allocate(
            &[],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Nothing".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, FreeIdsError::ObjectNotFound { .. }));
    }

    #[test]
    fn a_kind_without_member_numbers_is_rejected_by_name() {
        let error = allocate(
            &[object(ObjectKind::Codeunit, 50000, "Helper")],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Helper".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, FreeIdsError::UnsupportedObjectKind { .. }));
    }

    #[test]
    fn a_name_shared_by_a_table_and_a_page_needs_the_kind() {
        let objects = vec![
            object(ObjectKind::Table, 50000, "Work Order"),
            object(ObjectKind::Page, 50001, "Work Order"),
        ];
        let error = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Work Order".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, FreeIdsError::AmbiguousObject { .. }));

        let report = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                kind: Some(ObjectKind::Table),
                object: Some("Work Order".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.mode, FreeIdsMode::Field);
    }

    #[test]
    fn include_used_is_the_only_way_to_get_the_full_list() {
        let objects = vec![
            object(ObjectKind::Table, 50000, "A"),
            object(ObjectKind::Table, 50001, "B"),
        ];
        let lean = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        assert!(lean.used.is_empty());
        assert_eq!(lean.used_count, 2);

        let full = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                kind: Some(ObjectKind::Table),
                count: 1,
                include_used: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(full.used, vec![50000, 50001]);
    }

    #[test]
    fn the_default_answer_stays_small() {
        let objects: Vec<ObjectRecord> = (50000..50060)
            .map(|id| object(ObjectKind::Table, id, &format!("Table {id}")))
            .collect();
        let report = allocate(
            &objects,
            &ranges(&[(50000, 50099)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            json.len() < 300,
            "an answer about 60 used IDs must not carry them: {} bytes, {json}",
            json.len()
        );
    }

    #[test]
    fn count_is_clamped_to_the_published_maximum() {
        let report = allocate(
            &[],
            &ranges(&[(50000, 59999)]),
            &query(Some(ObjectKind::Table), 10_000),
        )
        .unwrap();
        assert_eq!(report.free.len(), MAX_COUNT);
    }

    #[test]
    fn member_queries_follow_qualified_and_imported_targets_in_multi_object_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P",
                "version":"1.0.0.0","idRanges":[{"from":50100,"to":50105}]}"#,
        )
        .unwrap();
        let workspace = Workspace::new();
        for (ns, n) in [("Red", 0), ("Blue", 1)] {
            workspace.file_index.add_file(root.join(format!("{ns}.al")), format!(r#"namespace {ns};
table 5010{n} "Job Card" {{ fields {{ field(5010{n}; F; Integer) {{ }} }} }}
enum 5010{n} "Job Card" {{ Extensible = true; value({}; V) {{ }} }}
tableextension 5010{n} "{ns} Fields" extends {ns}."jOb Card" {{ fields {{ field({}; G; Integer) {{ }} }} }}
enumextension 5010{n} "{ns} Values" extends {ns}."JOB Card" {{ value({}; W) {{ }} }}"#, 50101-n, 50102+n, 50103-n));
        }
        workspace.file_index.add_file(
            root.join("More.al"),
            r#"namespace Other;
using Red;
tableextension 50104 MoreFields extends "Job Card" { fields { field(50104; H; Integer) { } } }
enumextension 50104 MoreValues extends "Job Card" { value(50104; U) { } }"#
                .into(),
        );
        let ask = |name: &str, kind| {
            free_ids(
                &workspace,
                Some(root),
                &FreeIdsQuery {
                    object: Some(name.into()),
                    kind,
                    count: 6,
                    include_used: true,
                },
            )
        };
        for (name, used, free) in [
            (
                "red fields",
                vec![50100, 50102, 50104],
                vec![50101, 50103, 50105],
            ),
            (
                "Blue Fields",
                vec![50101, 50103],
                vec![50100, 50102, 50104, 50105],
            ),
            (
                "Red Values",
                vec![50101, 50103, 50104],
                vec![50100, 50102, 50105],
            ),
            (
                "Blue Values",
                vec![50100, 50102],
                vec![50101, 50103, 50104, 50105],
            ),
        ] {
            let report = ask(name, None).unwrap();
            assert_eq!(report.used, used, "{name}");
            assert_eq!(report.free, free, "{name}");
        }
        assert_eq!(
            ask(r#""MoreFields""#, None).unwrap().used,
            vec![50100, 50102, 50104]
        );
        assert_eq!(
            ask(r#"blue."Job Card""#, Some(ObjectKind::Enum))
                .unwrap()
                .used,
            vec![50100, 50102]
        );
        assert!(matches!(
            ask("Job Card", Some(ObjectKind::Table)),
            Err(FreeIdsError::AmbiguousObject { .. })
        ));
        let tables = free_ids(&workspace, Some(root), &query(Some(ObjectKind::Table), 2)).unwrap();
        assert_eq!(tables.free, vec![50102, 50103]);
    }

    fn load_dotted_package(workspace: &Workspace, n: i32) {
        use std::io::Write;
        let app = format!("00000000-0000-0000-0000-00000000001{n}");
        let manifest = format!(
            r#"<Package><App Id="{app}" Name="App{n}" Publisher="Tests" Version="1.0.0.0" /></Package>"#
        );
        let mut symbols = serde_json::json!({
            "TableExtensions": [{
                "Id": 60000+n, "Name": format!("Dotted {n}"),
                "TargetObject": format!("#{}#Red.Job", app.replace('-', "")),
                "Fields": [{"Id": 50101-n, "Name": "Taken"}]
            }]
        });
        if n == 0 {
            symbols["Tables"] = serde_json::json!([{"Id": 18, "Name": "Red.Job"}]);
        } else {
            symbols["Namespaces"] =
                serde_json::json!([{"Name":"Red", "Tables":[{"Id":19,"Name":"Job"}]}]);
        }
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (path, text) in [
            ("NavxManifest.xml", manifest),
            ("SymbolReference.json", symbols.to_string()),
        ] {
            zip.start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let mut bytes = b"NAVX".to_vec();
        bytes.resize(40, 0);
        bytes.extend(zip.finish().unwrap().into_inner());
        workspace.symbols.load_package_bytes(&bytes).unwrap();
    }

    #[test]
    fn workspace_literal_cannot_claim_an_app_qualified_package_extension() {
        let workspace = Workspace::new();
        load_dotted_package(&workspace, 1);
        workspace.file_index.add_file("/project/Local.al".into(), r#"table 50100 "Red.Job" { fields { field(50101; Literal; Integer) { } } }
tableextension 50100 QualifiedExt extends Red.Job { fields { field(50103; LocalField; Integer) { } } }
tableextension 50101 LiteralExt extends "Red.Job" { fields { field(50104; OtherField; Integer) { } } }"#.into());

        // The same query must give the same answer before and after the
        // call graph publishes its workspace copy to the symbol index.
        for warm in [false, true] {
            if warm {
                workspace.symbols.add_entries(&[al_symbols::SymbolEntry {
                    kind: ObjectKind::Table,
                    id: 50100,
                    name: "Red.Job".into(),
                    package: "workspace".into(),
                    ..Default::default()
                }]);
            }
            let ranges = ranges(&[(50100, 50104)]);
            let (objects, scopes) = collect_objects(&workspace, &ranges, true);
            for (name, free) in [
                ("QualifiedExt", vec![50101, 50102, 50104]),
                ("Dotted 1", vec![50101, 50102, 50104]),
                ("LiteralExt", vec![50100, 50102, 50103]),
            ] {
                let report = allocate_scoped(
                    &objects,
                    &scopes,
                    &ranges,
                    &FreeIdsQuery {
                        object: Some(name.into()),
                        count: 5,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(report.free, free, "{name}, warm={warm}");
            }
        }
    }

    #[test]
    fn app_id_distinguishes_a_literal_dot_from_a_qualified_target() {
        let workspace = Workspace::new();
        for n in [0, 1] {
            load_dotted_package(&workspace, n);
        }
        let ranges = ranges(&[(50100, 50101)]);
        let (objects, scopes) = collect_objects(&workspace, &ranges, true);
        for (name, free) in [
            (r#""Red.Job""#, 50100),
            (r#"Red."Job""#, 50101),
            ("Dotted 0", 50100),
            ("Dotted 1", 50101),
        ] {
            let report = allocate_scoped(
                &objects,
                &scopes,
                &ranges,
                &FreeIdsQuery {
                    object: Some(name.into()),
                    count: 2,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(report.free, vec![free], "{name}");
        }
    }

    #[test]
    fn matching_qualified_extension_names_with_different_bases_are_ambiguous() {
        let workspace = Workspace::new();
        for (id, base) in [(60000, "One"), (60001, "Two")] {
            workspace.symbols.add_entries(&[al_symbols::SymbolEntry {
                kind: ObjectKind::TableExtension,
                id,
                name: "Extra".into(),
                namespace: "Partner".into(),
                package: format!("App{id}"),
                extends: Some(base.into()),
                ..Default::default()
            }]);
        }
        let ranges = ranges(&[(50100, 50101)]);
        let (objects, scopes) = collect_objects(&workspace, &ranges, true);
        let query = FreeIdsQuery {
            kind: Some(ObjectKind::TableExtension),
            object: Some("Partner.Extra".into()),
            ..Default::default()
        };
        assert!(matches!(
            allocate_scoped(&objects, &scopes, &ranges, &query),
            Err(FreeIdsError::AmbiguousObject { .. })
        ));
    }

    #[test]
    fn quoted_package_targets_and_equal_display_labels_keep_all_ordinals() {
        use al_symbols::{EnumValueSymbol, SymbolEntry};
        let workspace = Workspace::new();
        for (id, package, target, ordinal) in [
            (18, "Base", None, 50100),
            (60000, "Partner", Some(r#""Job.Status""#), 50101),
            (60001, "Partner", Some("Job.Status"), 50102),
            (60002, "Other", Some(r#"Demo."job.STATUS""#), 50103),
        ] {
            workspace.symbols.add_entries(&[SymbolEntry {
                kind: if target.is_some() {
                    ObjectKind::EnumExtension
                } else {
                    ObjectKind::Enum
                },
                id,
                name: if target.is_some() {
                    "Extra"
                } else {
                    "Job.Status"
                }
                .into(),
                namespace: if target.is_some() {
                    format!("Ns{id}")
                } else {
                    "Demo".into()
                },
                package: package.into(),
                extends: target.map(str::to_owned),
                enum_values: vec![EnumValueSymbol {
                    is_obsolete: false,
                    ordinal,
                    name: format!("V{id}"),
                }],
                ..Default::default()
            }]);
        }
        let ranges = ranges(&[(50100, 50105)]);
        let (objects, scopes) = collect_objects(&workspace, &ranges, true);
        let report = allocate_scoped(
            &objects,
            &scopes,
            &ranges,
            &FreeIdsQuery {
                object: Some("Job.Status".into()),
                count: 2,
                include_used: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.used, vec![50100, 50101, 50102, 50103]);
        assert_eq!(report.free, vec![50104, 50105]);
    }

    /// Every object in a file, not just the first. A second table hidden behind
    /// the first is exactly the collision the allocator exists to prevent.
    #[test]
    fn a_multi_object_file_contributes_every_declaration() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/project/src/Pair.al"),
            r#"table 50100 "First Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
}

table 50101 "Second Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[100]) { }
    }
}

codeunit 50102 "Third Object"
{
}
"#
            .to_string(),
        );

        let (objects, _) = workspace_objects(&workspace, true);
        let mut named: Vec<(&str, i64)> = objects
            .iter()
            .map(|object| (object.name.as_str(), object.id))
            .collect();
        named.sort_unstable();
        assert_eq!(
            named,
            vec![
                ("First Table", 50100),
                ("Second Table", 50101),
                ("Third Object", 50102)
            ]
        );

        let report = allocate(
            &objects,
            &ranges(&[(50100, 50199)]),
            &query(Some(ObjectKind::Table), 1),
        )
        .unwrap();
        assert_eq!(
            report.next_free,
            Some(50102),
            "the second table in the file must count as used"
        );

        let fields = allocate(
            &objects,
            &ranges(&[(50100, 50199)]),
            &FreeIdsQuery {
                object: Some("Second Table".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fields.next_free, Some(3));
    }

    /// A file the index could not read may hold the ID, the field number or
    /// the object the caller asks about.
    #[test]
    fn no_id_is_named_while_a_source_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P",
                "version":"1.0.0.0","idRanges":[{"from":50100,"to":50199}]}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("One.al"), "table 50100 One { }").unwrap();
        let bad = dir.path().join("Two.al");
        std::fs::write(&bad, b"table 50101 Two { } // \xff").unwrap();
        let workspace = Workspace::new();
        workspace.file_index.scan(dir.path()).unwrap();

        let member = FreeIdsQuery {
            object: Some("One".to_string()),
            count: 1,
            ..Default::default()
        };
        let queries = [
            query(Some(ObjectKind::Table), 1),
            member,
            FreeIdsQuery::default(),
        ];
        for query in &queries {
            let error = free_ids(&workspace, Some(dir.path()), query).expect_err("must refuse");
            assert!(
                matches!(&error, FreeIdsError::IncompleteIndex(text) if text.contains("Two.al")),
                "{query:?}: {error}"
            );
        }

        std::fs::write(&bad, "table 50101 Two { }").unwrap();
        workspace.file_index.scan(dir.path()).unwrap();
        let report = free_ids(&workspace, Some(dir.path()), &queries[0]).unwrap();
        assert_eq!(report.next_free, Some(50102));
    }

    /// Field numbers and the `extends` target must survive the trip through the
    /// workspace index, not only the hand-built records the other tests use.
    #[test]
    fn workspace_collection_reads_extension_targets_and_field_numbers() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/project/src/CustomerExt.al"),
            r#"tableextension 50100 "Customer Ext" extends Customer
{
    fields
    {
        field(50100; "Our Code"; Code[20]) { }
        field(50102; "Our Date"; Date) { }
    }
}
"#
            .to_string(),
        );

        let (objects, _) = workspace_objects(&workspace, true);
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].extends.as_deref(), Some("Customer"));
        assert_eq!(
            objects[0].members,
            vec![
                (50100, "Our Code".to_string()),
                (50102, "Our Date".to_string())
            ]
        );

        let report = allocate(
            &objects,
            &ranges(&[(50100, 50199)]),
            &FreeIdsQuery {
                object: Some("Customer Ext".to_string()),
                count: 2,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.free, vec![50101, 50103]);
    }

    #[test]
    fn workspace_collection_reads_enum_ordinals() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/project/src/Status.al"),
            r#"enum 50130 "Work Order Status"
{
    Extensible = true;

    value(0; Open) { Caption = 'Open'; }
    value(1; Released) { Caption = 'Released'; }
}
"#
            .to_string(),
        );

        let (objects, _) = workspace_objects(&workspace, true);
        let report = allocate(
            &objects,
            &ranges(&[(50100, 50199)]),
            &FreeIdsQuery {
                object: Some("Work Order Status".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.mode, FreeIdsMode::Value);
        assert_eq!(report.next_free, Some(2));
    }

    #[test]
    fn a_missing_base_table_is_flagged_rather_than_assumed_empty() {
        let ours = extension(
            ObjectKind::TableExtension,
            50000,
            "Ghost Ext",
            "Absent Table",
            &[],
        );
        let report = allocate(
            &[ours],
            &ranges(&[(50000, 50099)]),
            &FreeIdsQuery {
                object: Some("Ghost Ext".to_string()),
                count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Absent Table")),
            "{:?}",
            report.warnings
        );
    }
}
