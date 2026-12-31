//! Dependency impact analysis query.
//!
//! "If I change this symbol, what breaks?" Searches the symbol index and workspace
//! files for all consumers of a named symbol (table field, procedure, object, etc.).

use al_syntax::IdentifierText;
use std::sync::Arc;

use al_symbols::{ObjectKind, SymbolEntry};
use serde::Serialize;

use crate::workspace_sources::{self, WorkspaceSource};
use al_workspace::Workspace;

/// How a consumer references the symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ImpactType {
    /// Field displayed on a page.
    Display,
    /// Field/procedure read in code.
    Read,
    /// Field used as a filter or key.
    Filter,
    /// Procedure called from another object.
    Call,
    /// Field assigned (`Rec.Field := ...`).
    Write,
    /// Object extended by an extension object.
    Extends,
    /// Event subscribed to.
    Subscribe,
    /// The object that declares the queried member. Reported so the agent can
    /// find the definition, and kept distinct from a consumer because changing
    /// a field does not "break" the table that declares it.
    Declares,
}

/// How sure the analysis is that the reported consumer really uses the queried
/// symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ImpactConfidence {
    /// The reference was bound to the queried symbol — through the symbol
    /// index, a source-table/extends relationship, or a receiver in the source
    /// that resolves to the queried object.
    #[default]
    High,
    /// The name matches but no receiver could be bound to the queried object,
    /// so the consumer may be an unrelated same-named identifier.
    Low,
}

/// A single consumer of the queried symbol.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpactEntry {
    #[serde(rename = "k")]
    pub kind: ObjectKind,
    pub id: i32,
    #[serde(rename = "n")]
    pub name: String,
    /// Which procedure references the symbol (if applicable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proc: Option<String>,
    /// Which field references the symbol (if applicable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// How the symbol is consumed.
    #[serde(rename = "type")]
    pub impact_type: ImpactType,
    /// Package the consumer belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// How sure the analysis is about this consumer.
    #[serde(default)]
    pub confidence: ImpactConfidence,
    /// Why the confidence is not `high` (only set for low-confidence entries).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImpactError {
    #[error("impact analysis refused an incomplete workspace snapshot: {reason}")]
    IncompleteWorkspace { reason: String },
}

/// Find all consumers of a symbol across the symbol index and workspace files.
///
/// The `symbol` argument can be:
/// - An object name: `"Customer"` — finds extensions, page source tables, etc.
/// - A qualified field: `"Customer.\"Credit Limit\""` or `Customer.Credit Limit`
/// - A qualified procedure: `"Sales-Post.PostDocument"`
///
/// Returns a list of impact entries describing how each consumer references the symbol.
///
/// Uses targeted index lookups (`get_extensions_of`, `get_by_kind`) for the
/// extends/source-table checks. The member-scoped checks (event subscriber,
/// parameter types, table relations) still require iterating all entries
/// because no reverse-index exists from member-name to consumer; that scan is
/// gated behind `member_part.is_some()` to avoid running it for object-only
/// queries.
pub fn impact(workspace: &Workspace, symbol: &str) -> Result<Vec<ImpactEntry>, ImpactError> {
    let workspace_sources = workspace_sources::snapshot(workspace).map_err(|error| {
        ImpactError::IncompleteWorkspace {
            reason: error.to_string(),
        }
    })?;
    let (object_part, member_part) = parse_symbol(symbol);
    let mut results = Vec::new();

    // Bounded: only kinds that can carry a SourceTable property.
    const SOURCE_TABLE_KINDS: &[ObjectKind] = &[
        ObjectKind::Page,
        ObjectKind::PageExtension,
        ObjectKind::Report,
        ObjectKind::ReportExtension,
        ObjectKind::Query,
    ];
    // Extending an object, or building a page on it, uses the object and not
    // each of its members (as in `WorkspaceImpactIndex::consumers`): a field
    // query listed every extension of Customer as a certain consumer. The
    // source scan below reports the workspace pages and extensions that use
    // the member.
    if member_part.is_none() {
        // Bounded: only extensions of the named object via the by_extends index.
        for entry in workspace.symbols.get_extensions_of(&object_part) {
            check_extends(&entry, &object_part, None, &mut results);
        }

        for kind in SOURCE_TABLE_KINDS {
            for entry in workspace.symbols.get_by_kind(*kind) {
                check_source_table(&workspace.symbols, &entry, &object_part, &mut results);
            }
        }
    } else {
        // Package code has no source to scan, so whether a package page or
        // extension uses the member cannot be checked. List the ones built
        // on the object as possible consumers rather than as none at all;
        // the workspace's own are found by the source scan below.
        let start = results.len();
        for entry in workspace.symbols.get_extensions_of(&object_part) {
            if !al_symbols::source_availability::is_workspace_package(&entry.package) {
                check_extends(&entry, &object_part, None, &mut results);
            }
        }
        for kind in SOURCE_TABLE_KINDS {
            for entry in workspace.symbols.get_by_kind(*kind) {
                if !al_symbols::source_availability::is_workspace_package(&entry.package) {
                    check_source_table(&workspace.symbols, &entry, &object_part, &mut results);
                }
            }
        }
        for entry in &mut results[start..] {
            entry.confidence = ImpactConfidence::Low;
            entry.note = Some(
                "uses the object; whether it uses this member is not known without its source"
                    .to_string(),
            );
        }
    }

    // Member-scoped scan (full pass — no reverse index available).
    if let Some(member) = &member_part {
        for entry in workspace.symbols.all_entries() {
            check_member_consumers(&entry, &object_part, None, member, &mut results);
        }
    } else {
        // Object-scoped scan: parameter-type and TableRelation references to the
        // base object. These do not depend on a member, so they belong in the
        // object-only query (a member query like `Customer.OnBeforePost` must not
        // report every method that merely takes a `Record Customer` parameter).
        for entry in workspace.symbols.all_entries() {
            check_object_consumers(&entry, &object_part, &mut results);
        }
    }

    if let Some(member) = &member_part {
        search_workspace_files_for_member(
            &workspace_sources,
            &object_part,
            None,
            member,
            &mut results,
        );
    } else {
        search_workspace_files(&workspace_sources, &object_part, None, &mut results);
    }

    sort_and_dedupe(&mut results);
    Ok(results)
}

/// The workspace's own consumers of many symbols, from one snapshot.
///
/// [`impact`] snapshots the workspace and scans every symbol entry, package
/// entries included, on each call. A package diff asks about hundreds of
/// changed symbols and only cares which of them the workspace uses, so this
/// takes the snapshot once and scans only the workspace's entries.
pub struct WorkspaceImpactIndex<'a> {
    symbols: &'a al_symbols::SymbolIndex,
    sources: Vec<WorkspaceSource>,
    entries: Vec<Arc<SymbolEntry>>,
}

impl<'a> WorkspaceImpactIndex<'a> {
    pub fn new(workspace: &'a Workspace) -> Result<Self, ImpactError> {
        let sources = workspace_sources::snapshot(workspace).map_err(|error| {
            ImpactError::IncompleteWorkspace {
                reason: error.to_string(),
            }
        })?;
        let entries = workspace
            .symbols
            .all_entries()
            .into_iter()
            .filter(|entry| {
                !entry.synthetic
                    && al_symbols::source_availability::is_workspace_package(&entry.package)
            })
            .collect();
        Ok(Self {
            symbols: &workspace.symbols,
            sources,
            entries,
        })
    }

    /// Workspace consumers of `symbol` (`Object` or `Object.Member`), in
    /// [`impact`]'s row shape. For a member, only the code that uses that
    /// member counts; an extension of the object or a page built on it is a
    /// use of the object.
    ///
    /// With `kind`, a use has to be able to name an object of that kind: page
    /// "Payment Terms" and table "Payment Terms" share a name, and a
    /// `Record "Payment Terms"` variable does not use the page.
    pub fn consumers(&self, symbol: &str, kind: Option<ObjectKind>) -> Vec<ImpactEntry> {
        const SOURCE_TABLE_KINDS: &[ObjectKind] = &[
            ObjectKind::Page,
            ObjectKind::PageExtension,
            ObjectKind::Report,
            ObjectKind::ReportExtension,
            ObjectKind::Query,
        ];
        let (object_part, member_part) = parse_symbol(symbol);
        let mut results = Vec::new();
        for entry in &self.entries {
            match &member_part {
                Some(member) => {
                    check_member_consumers(entry, &object_part, kind, member, &mut results)
                }
                // Extending an object, or showing it as a page's source
                // table, is a use of the object. It is not a use of each of
                // its members: listing every table extension of Customer
                // against each removed Customer field buried the real uses.
                None => {
                    check_extends(entry, &object_part, kind, &mut results);
                    // A source table, a `Record` parameter and a
                    // `TableRelation` all name a table.
                    if kind_allows(kind, ObjectKind::Table) {
                        if SOURCE_TABLE_KINDS.contains(&entry.kind) {
                            check_source_table(self.symbols, entry, &object_part, &mut results);
                        }
                        check_object_consumers(entry, &object_part, &mut results);
                    }
                }
            }
        }
        match &member_part {
            Some(member) => search_workspace_files_for_member(
                &self.sources,
                &object_part,
                kind,
                member,
                &mut results,
            ),
            None => search_workspace_files(&self.sources, &object_part, kind, &mut results),
        }
        sort_and_dedupe(&mut results);
        results
    }
}

/// Parse a symbol specifier into (object_name, optional_member_name).
///
/// Examples:
/// - `"Customer"` → `("Customer", None)`
/// - `"Customer.\"Credit Limit\""` → `("Customer", Some("Credit Limit"))`
/// - `"Sales-Post.PostDocument"` → `("Sales-Post", Some("PostDocument"))`
fn parse_symbol(symbol: &str) -> (String, Option<String>) {
    if let Some(dot_pos) = find_unquoted_dot(symbol) {
        let object = symbol[..dot_pos].unquote_identifier().into_owned();
        let member = symbol[dot_pos + 1..].unquote_identifier().into_owned();
        (object, Some(member))
    } else {
        (symbol.unquote_identifier().into_owned(), None)
    }
}

fn find_unquoted_dot(s: &str) -> Option<usize> {
    let mut in_quotes = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => return Some(i),
            _ => {}
        }
    }
    None
}

/// Whether a use that names an object of `candidate` kind counts under the
/// `kind` filter. No filter keeps everything.
fn kind_allows(kind: Option<ObjectKind>, candidate: ObjectKind) -> bool {
    kind.is_none_or(|kind| kind == candidate)
}

/// Whether a reference written with `keyword` (`Record`, `Page`, `Codeunit`,
/// `Database`, ...) can name an object of `kind`. A keyword that names no
/// object kind (`TestPage`, a variable name) cannot rule the reference out.
fn keyword_allows(keyword: &str, kind: Option<ObjectKind>) -> bool {
    let Some(kind) = kind else {
        return true;
    };
    let keyword = keyword.trim();
    if keyword.eq_ignore_ascii_case("record") || keyword.eq_ignore_ascii_case("database") {
        return kind == ObjectKind::Table;
    }
    keyword
        .parse::<ObjectKind>()
        .map_or(true, |named| named == kind)
}

/// The word written just before `offset`, skipping `::` and whitespace:
/// `Record` in `Record "Payment Terms"`, `Page` in `Page::"Payment Terms"`.
fn keyword_before(text: &str, offset: usize) -> Option<&str> {
    let before = text.get(..offset)?.trim_end();
    let before = before.strip_suffix("::").unwrap_or(before).trim_end();
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |(index, c)| index + c.len_utf8());
    let word = &before[start..];
    (!word.is_empty()).then_some(word)
}

/// Push an Extends impact for an entry already known to extend `target_object`.
///
/// `entry` comes from `get_extensions_of(target_object)`, so the by_extends index
/// has already done a case-insensitive name match. The double-check below is
/// retained as a defence against stale index state.
fn check_extends(
    entry: &Arc<SymbolEntry>,
    target_object: &str,
    kind: Option<ObjectKind>,
    results: &mut Vec<ImpactEntry>,
) {
    if kind.is_some() && entry.kind.base_kind() != kind {
        return;
    }
    let target_lower = target_object.identifier_key();
    if let Some(ref extends_name) = entry.extends {
        if extends_name.identifier_key() == target_lower {
            results.push(ImpactEntry {
                kind: entry.kind,
                id: entry.id,
                name: entry.name.clone(),
                proc: None,
                field: None,
                impact_type: ImpactType::Extends,
                package: Some(entry.package.clone()),
                confidence: ImpactConfidence::High,
                note: None,
            });
        }
    }
}

/// Check a Page/Report/Query entry for a SourceTable property or a data item
/// on `target_object`.
fn check_source_table(
    symbols: &al_symbols::SymbolIndex,
    entry: &Arc<SymbolEntry>,
    target_object: &str,
    results: &mut Vec<ImpactEntry>,
) {
    let mut push = |impact_type| {
        results.push(ImpactEntry {
            kind: entry.kind,
            id: entry.id,
            name: entry.name.clone(),
            proc: None,
            field: None,
            impact_type,
            package: Some(entry.package.clone()),
            confidence: ImpactConfidence::High,
            note: None,
        });
    };
    if symbols
        .table_property(entry, "SourceTable")
        .is_some_and(|table| table.is_identifier(target_object))
    {
        push(ImpactType::Display);
    }
    if entry
        .data_item_tables
        .iter()
        .any(|table| table.is_identifier(target_object))
    {
        push(ImpactType::Read);
    }
}

/// Member-scoped check: event subscribers targeting `object::member`.
///
/// Only EventSubscriber attributes are member-specific. Parameter-type and
/// TableRelation references depend on the object alone and are handled by
/// [`check_object_consumers`] in the object-only query; reporting them here
/// would falsely flag every method taking a `Record <object>` parameter for a
/// member query such as `Customer.OnBeforePost`.
fn check_member_consumers(
    entry: &Arc<SymbolEntry>,
    target_object: &str,
    kind: Option<ObjectKind>,
    member: &str,
    results: &mut Vec<ImpactEntry>,
) {
    let target_lower = target_object.identifier_key();
    let member_lower = member.identifier_key();
    for method in &entry.methods {
        // The attribute carries (event-element-name, target-object, target-event)
        // so it must have at least 3 arguments; otherwise it cannot identify a
        // concrete event and is skipped.
        for attr in &method.attributes {
            // AL attribute names are case-insensitive and workspace-derived
            // `SymbolEntry` attributes preserve the source casing, so a source
            // `[eventsubscriber(...)]` must still match.
            if !attr
                .name
                .eq_ignore_ascii_case(al_insight::attr_names::EVENT_SUBSCRIBER)
                || attr.arguments.len() < 3
            {
                continue;
            }
            let target_obj_arg = attr.arguments.get(1).and_then(|s| {
                let s = s.trim();
                if let Some(pos) = s.find("::") {
                    // `Codeunit::"Sales-Post"`, `Database::Customer`.
                    if !keyword_allows(&s[..pos], kind) {
                        return None;
                    }
                    Some(
                        s[pos + 2..]
                            .trim_matches('"')
                            .trim_matches('\'')
                            .identifier_key(),
                    )
                } else {
                    Some(s.trim_matches('"').trim_matches('\'').identifier_key())
                }
            });
            let target_event_arg = attr.arguments.get(2).map(|s| {
                s.trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .identifier_key()
            });

            if target_obj_arg.as_deref() == Some(&target_lower)
                && target_event_arg.as_deref() == Some(&member_lower)
            {
                results.push(ImpactEntry {
                    kind: entry.kind,
                    id: entry.id,
                    name: entry.name.clone(),
                    proc: Some(method.name.clone()),
                    field: None,
                    impact_type: ImpactType::Subscribe,
                    package: Some(entry.package.clone()),
                    confidence: ImpactConfidence::High,
                    note: None,
                });
            }
        }
    }
}

/// Object-scoped checks: parameter types and field TableRelations referencing
/// `target_object`.
///
/// Uses the precise `Record`/TableRelation parsers from `insight::analysis`
/// rather than substring matching, so querying `Customer` does not falsely
/// match `Record "CustomerBank"` or `TableRelation = "CustomerVendor"`.
fn check_object_consumers(
    entry: &Arc<SymbolEntry>,
    target_object: &str,
    results: &mut Vec<ImpactEntry>,
) {
    use al_insight::analysis::{extract_table_relation_tables, is_record_of};

    for method in &entry.methods {
        for param in &method.parameters {
            if is_record_of(&param.type_name, target_object) {
                results.push(ImpactEntry {
                    kind: entry.kind,
                    id: entry.id,
                    name: entry.name.clone(),
                    proc: Some(method.name.clone()),
                    field: None,
                    impact_type: ImpactType::Read,
                    package: Some(entry.package.clone()),
                    confidence: ImpactConfidence::High,
                    note: None,
                });
                break;
            }
        }
    }

    // Procedure signatures do not include object-scope record variables.
    for var in &entry.variables {
        if is_record_of(&var.type_name, target_object) {
            results.push(ImpactEntry {
                kind: entry.kind,
                id: entry.id,
                name: entry.name.clone(),
                proc: None,
                field: None,
                impact_type: ImpactType::Read,
                package: Some(entry.package.clone()),
                confidence: ImpactConfidence::High,
                note: None,
            });
            break;
        }
    }

    for field in &entry.fields {
        for prop in &field.properties {
            // Every branch of a conditional `TableRelation` is a consumer, not
            // just the first one.
            if prop.name.eq_ignore_ascii_case("TableRelation")
                && extract_table_relation_tables(&prop.value)
                    .iter()
                    .any(|table| table.is_identifier(target_object))
            {
                results.push(ImpactEntry {
                    kind: entry.kind,
                    id: entry.id,
                    name: entry.name.clone(),
                    proc: None,
                    field: Some(field.name.clone()),
                    impact_type: ImpactType::Filter,
                    package: Some(entry.package.clone()),
                    confidence: ImpactConfidence::High,
                    note: None,
                });
            }
        }
    }
}

fn search_workspace_files(
    workspace_sources: &[WorkspaceSource],
    search_name: &str,
    kind: Option<ObjectKind>,
    results: &mut Vec<ImpactEntry>,
) {
    for source in workspace_sources {
        // Per object declaration, not per file: a file may hold several
        // objects, and a hit anywhere in it was reported as the first one.
        for (object, node) in source.object_nodes() {
            let refs = al_syntax::find_variable_references_under(node, &source.text, search_name);
            // `Record "Payment Terms"` does not name page "Payment Terms".
            let names_kind = refs.iter().any(|reference| {
                keyword_before(&source.text, reference.start_byte)
                    .is_none_or(|keyword| keyword_allows(keyword, kind))
            });
            if !names_kind {
                continue;
            }
            results.push(ImpactEntry {
                kind: object.kind,
                id: object.normalized_id,
                name: object.info.name.clone(),
                proc: None,
                field: None,
                impact_type: ImpactType::Read,
                package: None,
                confidence: ImpactConfidence::High,
                note: None,
            });
        }
    }
}

/// Member-scoped workspace search: report a file as a *confident* consumer only
/// when one of its occurrences of `member` is qualified by a receiver that
/// resolves to `object_name`.
///
/// Searching the *member name alone* — as this used to — reported any
/// same-named identifier of an unrelated object as a consumer. When no
/// occurrence can be bound (an unqualified use outside the declaring object, or
/// a receiver whose type is not declared in this file), the file is still
/// reported but marked [`ImpactConfidence::Low`] rather than asserted.
fn search_workspace_files_for_member(
    workspace_sources: &[WorkspaceSource],
    object_name: &str,
    kind: Option<ObjectKind>,
    member: &str,
    results: &mut Vec<ImpactEntry>,
) {
    let object_lower = object_name.identifier_key();
    for source in workspace_sources {
        // Per object declaration, not per file: a file may hold several
        // objects, and the receiver bindings, the `extends` target and the
        // `SourceTable` of the first one decided the verdict for all of them.
        for (object, node) in source.object_nodes() {
            let refs = al_syntax::find_variable_references_under(node, &source.text, member);
            if refs.is_empty() {
                continue;
            }

            let object_text = object.text(&source.text);
            let declares_target = (object.info.name.identifier_key() == object_lower
                && kind_allows(kind, object.kind))
                || (extends_target(object_text, &object_lower)
                    && (kind.is_none() || object.kind.base_kind() == kind));
            // A page/report/query bound to the table through `SourceTable` is the
            // ordinary consumer of a field, and `Rec` inside it is that table. The
            // survey saw every such page reported as `confidence: low`.
            let source_table_target = kind_allows(kind, ObjectKind::Table)
                && source_table_of(object_text)
                    .is_some_and(|table| table.identifier_key() == object_lower);

            // Resolve at the use: two procedures can give the same local
            // different types, and a parameter can shadow a global.
            let resolver = al_syntax::TypeResolver::new(&source.tree, &source.text);
            let mut declaration = false;
            let best = refs
                .iter()
                .filter_map(|reference| {
                    let Some(use_type) = use_of(node, &source.text, reference) else {
                        declaration = true;
                        return None;
                    };
                    let bound = if let Some(receiver) =
                        receiver_of(node, &source.text, reference.start_byte)
                    {
                        let position =
                            al_syntax::ts_range_to_syntax(reference, source.text.as_bytes()).start;
                        match resolver
                            .resolve_type(&receiver, position)
                            .as_ref()
                            .and_then(|v| receiver_matches(v, object_name, kind))
                        {
                            Some(false) => return None,
                            Some(true) => true,
                            None => {
                                receiver.is_identifier(object_name)
                                    || ((declares_target || source_table_target)
                                        && matches!(
                                            receiver.identifier_key().as_str(),
                                            "rec" | "xrec"
                                        ))
                            }
                        }
                    } else {
                        declares_target || source_table_target
                    };
                    Some((bound, use_type))
                })
                // An unresolved write must not promote a confirmed read to a write.
                .max_by_key(|(bound, use_type)| {
                    (
                        *bound,
                        match use_type {
                            ImpactType::Write => 3,
                            ImpactType::Call => 2,
                            ImpactType::Filter => 1,
                            _ => 0,
                        },
                    )
                });
            if best.is_none() && !(declares_target && declaration) {
                continue;
            }
            let bound = declares_target || best.is_some_and(|(bound, _)| bound);
            let use_type = best.map(|(_, use_type)| use_type);
            let impact_type = if declares_target {
                ImpactType::Declares
            } else if source_table_target && use_type.is_none_or(|t| t == ImpactType::Read) {
                ImpactType::Display
            } else {
                use_type.unwrap_or(ImpactType::Read)
            };
            // The declaring object can use its own member too: an internal
            // call used to vanish into the `declares` row.
            if let (true, Some(use_type)) = (declares_target, use_type) {
                results.push(ImpactEntry {
                    kind: object.kind,
                    id: object.normalized_id,
                    name: object.info.name.clone(),
                    proc: None,
                    field: None,
                    impact_type: use_type,
                    package: None,
                    confidence: ImpactConfidence::High,
                    note: None,
                });
            }
            results.push(ImpactEntry {
                kind: object.kind,
                id: object.normalized_id,
                name: object.info.name.clone(),
                proc: None,
                field: None,
                impact_type,
                package: None,
                confidence: if bound {
                    ImpactConfidence::High
                } else {
                    ImpactConfidence::Low
                },
                note: if bound {
                    None
                } else {
                    Some(format!(
                        "name match only — no receiver in this object resolves to '{object_name}'"
                    ))
                },
            });
        }
    }
}

/// How the reference at `reference` uses the name: `None` for the
/// declaration itself, `Call` before `(`, `Write` before an assignment, and
/// `Read` otherwise.
pub(super) fn use_of(
    root: tree_sitter::Node<'_>,
    text: &str,
    reference: &tree_sitter::Range,
) -> Option<ImpactType> {
    let mut node = root.descendant_for_byte_range(reference.start_byte, reference.end_byte)?;
    // Climb through the wrappers that span exactly the name.
    while let Some(parent) = node.parent() {
        if parent.start_byte() != reference.start_byte || parent.end_byte() != reference.end_byte {
            if matches!(
                parent.kind(),
                "procedure_declaration"
                    | "trigger_declaration"
                    | "event_procedure_declaration"
                    | "regular_variable_declaration"
                    | "parameter"
                    | "enum_value_declaration"
            ) && parent
                .child_by_field_name("name")
                .is_some_and(|name| name.start_byte() == reference.start_byte)
            {
                return None;
            }
            break;
        }
        node = parent;
    }
    if is_field_declaration_name(text, reference.start_byte) {
        return None;
    }
    if let Some((_, use_type)) = field_argument_call(root, text, reference.start_byte) {
        return Some(use_type);
    }
    let after = al_syntax::context::after_trivia(text.get(reference.end_byte..)?);
    Some(if after.starts_with('(') {
        ImpactType::Call
    } else if [":=", "+=", "-=", "*=", "/="]
        .iter()
        .any(|operator| after.starts_with(operator))
    {
        ImpactType::Write
    } else {
        ImpactType::Read
    })
}

/// Whether the name at `offset` is a table field's own name, the second
/// part of `field(50100; "Loyalty Tier"; Code[10])`. The grammar parses the
/// `field(...)` metadata generically, with no declaration node to ask.
fn is_field_declaration_name(text: &str, offset: usize) -> bool {
    let Some(before) = text.get(..offset) else {
        return false;
    };
    let Some(before) = before.trim_end().strip_suffix(';') else {
        return false;
    };
    let before = before.trim_end();
    let digits = before.trim_end_matches(|c: char| c.is_ascii_digit());
    if digits.len() == before.len() {
        return false;
    }
    let Some(before) = digits.trim_end().strip_suffix('(') else {
        return false;
    };
    let before = before.trim_end();
    before.len() >= 5
        && before.is_char_boundary(before.len() - 5)
        && before[before.len() - 5..].eq_ignore_ascii_case("field")
}

/// Sort the rows, workspace rows first, then drop rows that repeat another:
/// an exact duplicate, an object-level row (no procedure or field) that a
/// more specific row of the same object and type already reports, and an
/// object-level `read` of an object that has a row saying more.
/// `Cust Subs read` was listed once from its symbol entry, with the
/// procedure, and again from the source scan. `Cust Ext` was both `extends`
/// and `read` because its header names the table.
fn sort_and_dedupe(results: &mut Vec<ImpactEntry>) {
    // Workspace rows omit `package`: the source scan never set it, and rows
    // from the workspace's symbol entries said "workspace", so the same kind
    // of row came back in two shapes and did not dedupe against each other.
    for entry in results.iter_mut() {
        if entry
            .package
            .as_deref()
            .is_some_and(al_symbols::source_availability::is_workspace_package)
        {
            entry.package = None;
        }
    }
    // The scans walk `SymbolIndex::all_entries`, whose order is the iteration
    // order of a `DashMap` and differs between two builds over the same
    // packages. Sorting on every field fixes the row order, and which of two
    // duplicates the `retain` below keeps.
    results.sort_by_cached_key(|entry| {
        (
            entry.package.clone(),
            entry.kind,
            entry.name.identifier_key(),
            entry.name.clone(),
            entry.id,
            entry.proc.clone(),
            entry.field.clone(),
            entry.impact_type,
            entry.confidence,
            entry.note.clone(),
        )
    });
    let key = |entry: &ImpactEntry| (entry.kind, entry.name.identifier_key(), entry.impact_type);
    let object_level = |entry: &ImpactEntry| entry.proc.is_none() && entry.field.is_none();
    let specific: std::collections::HashSet<_> = results
        .iter()
        .filter(|entry| !object_level(entry))
        .map(key)
        .collect();
    let described: std::collections::HashSet<_> = results
        .iter()
        .filter(|entry| !object_level(entry) || entry.impact_type != ImpactType::Read)
        .map(|entry| (entry.kind, entry.name.identifier_key()))
        .collect();
    let mut seen = std::collections::HashSet::new();
    results.retain(|entry| {
        if object_level(entry) && specific.contains(&key(entry)) {
            return false;
        }
        if object_level(entry)
            && entry.impact_type == ImpactType::Read
            && described.contains(&(entry.kind, entry.name.identifier_key()))
        {
            return false;
        }
        seen.insert((
            key(entry),
            entry.proc.clone(),
            entry.field.clone(),
            entry.package.clone(),
        ))
    });
}

/// The `SourceTable` property value declared in an AL page, report or query
/// source file, unquoted.
fn source_table_of(text: &str) -> Option<&str> {
    for line in text.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.splitn(2, '=');
        let key = parts.next()?.trim();
        if !key.eq_ignore_ascii_case("SourceTable") {
            continue;
        }
        let value = parts.next()?.trim().trim_end_matches(';').trim();
        return Some(
            value
                .strip_prefix('"')
                .and_then(|inner| inner.split('"').next())
                .unwrap_or(value),
        );
    }
    None
}

/// Whether the object declared at the top of `text` is an extension of
/// `object_lower` (`… extends "Customer"`).
fn extends_target(text: &str, object_lower: &str) -> bool {
    let Some(header) = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("//"))
    else {
        return false;
    };
    let lower = header.to_lowercase();
    let Some(position) = lower.find(" extends ") else {
        return false;
    };
    let rest = header[position + " extends ".len()..].trim();
    let name = rest
        .strip_prefix('"')
        .and_then(|inner| inner.split('"').next())
        .unwrap_or_else(|| rest.split_whitespace().next().unwrap_or(""));
    name.identifier_key() == object_lower
}

/// A resolved implicit record can confirm a use (e.g. TableNo in OnRun).
/// Only explicit bindings rule out the enclosing object and SourceTable fallback.
fn receiver_matches(
    variable: &al_syntax::VariableDecl,
    object_name: &str,
    kind: Option<ObjectKind>,
) -> Option<bool> {
    use al_syntax::VariableScope;
    if matches!(
        variable.scope,
        VariableScope::SelfImplicit | VariableScope::TriggerImplicit
    ) {
        return (variable.type_name.eq_ignore_ascii_case("Record")
            && kind_allows(kind, ObjectKind::Table)
            && variable
                .type_subtype
                .as_deref()
                .is_some_and(|table| table.is_identifier(object_name)))
        .then_some(true);
    }
    Some(
        keyword_allows(&variable.type_name, kind)
            && variable.type_subtype.as_deref().is_some_and(|subtype| {
                if variable.subtype_is_qualified {
                    al_syntax::name_without_namespace(subtype)
                        .unquote_identifier()
                        .is_identifier(object_name)
                } else {
                    subtype.is_identifier(object_name)
                }
            }),
    )
}

/// Record methods whose first argument names a field, and what the call
/// does with it. `Cust.Validate("Loyalty Tier", X)` is the usual way to
/// write a field, and was reported as an unbound read.
const FIELD_ARGUMENT_METHODS: &[(&str, ImpactType)] = &[
    ("validate", ImpactType::Write),
    ("modifyall", ImpactType::Write),
    ("setrange", ImpactType::Filter),
    ("setfilter", ImpactType::Filter),
    ("testfield", ImpactType::Read),
    ("calcfields", ImpactType::Read),
    ("calcsums", ImpactType::Read),
    ("setloadfields", ImpactType::Read),
    ("fieldno", ImpactType::Read),
    ("fieldcaption", ImpactType::Read),
];

/// When the name at `offset` is the first argument of `Receiver.Method(`
/// and the method takes a field there, the receiver and the use.
fn field_argument_call(
    root: tree_sitter::Node<'_>,
    text: &str,
    offset: usize,
) -> Option<(String, ImpactType)> {
    let before = before_trivia(root, text.get(..offset)?).strip_suffix('(')?;
    let before = before_trivia(root, before);
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |(index, c)| index + c.len_utf8());
    let method = &before[start..];
    let (_, use_type) = FIELD_ARGUMENT_METHODS
        .iter()
        .find(|(name, _)| name.is_identifier(method))?;
    Some((receiver_before(root, text, start)?, *use_type))
}

/// The record a member at `offset` belongs to: the receiver before its
/// `.`, or the receiver of the record method it is the field argument of.
fn receiver_of(root: tree_sitter::Node<'_>, text: &str, offset: usize) -> Option<String> {
    receiver_before(root, text, offset)
        .or_else(|| field_argument_call(root, text, offset).map(|(r, _)| r))
}

/// Backward counterpart of after_trivia. Use the parsed comment ranges so
/// delimiters inside quoted identifiers and strings remain part of the token.
fn before_trivia<'a>(root: tree_sitter::Node<'_>, mut prefix: &'a str) -> &'a str {
    loop {
        let code = prefix.trim_end();
        if !code.ends_with("*/") && !prefix[code.len()..].contains(['\r', '\n']) {
            return code;
        }
        // Documentation comments can have nested text and tag nodes.
        let last = root.descendant_for_byte_range(code.len().saturating_sub(1), code.len());
        let Some(comment) = std::iter::successors(last, |node| node.parent())
            .find(|node| node.kind() == "comment" && node.start_byte() < code.len())
        else {
            return code;
        };
        prefix = &code[..comment.start_byte()];
    }
}

/// The receiver identifier immediately preceding the `.` before `offset`, if
/// the occurrence at `offset` is a member access.
fn receiver_before(root: tree_sitter::Node<'_>, text: &str, offset: usize) -> Option<String> {
    let before = before_trivia(root, text.get(..offset)?).strip_suffix('.')?;
    let before = before_trivia(root, before);
    let receiver = al_syntax::context::extract_last_identifier(before);
    (!receiver.is_empty()).then(|| receiver.replace("\"\"", "\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::*;
    use al_workspace::Workspace;
    use std::path::PathBuf;

    #[test]
    fn receiver_scan_handles_nbsp() {
        // NBSP and section sign are two bytes each. Each scan must step over
        // the whole character, not `index + 1`, or the slice panics.
        for sep in ["\u{a0}", "\u{a7}"] {
            let text = format!("x{sep}Cust.SetRange(\"Name\", 1)");
            let name = text.find("\"Name\"").unwrap();
            let tree = al_syntax::AlParser::parse_quick(&text).tree;
            let call =
                field_argument_call(tree.root_node(), &text, name).map(|(receiver, _)| receiver);
            assert_eq!(call, Some("Cust".to_string()));
            assert_eq!(
                receiver_before(tree.root_node(), &text, text.find("SetRange").unwrap()),
                Some("Cust".to_string())
            );

            let page = format!("x{sep}Page");
            assert_eq!(keyword_before(&page, page.len()), Some("Page"));
        }
    }

    #[test]
    fn parse_symbol_unescapes_a_doubled_quote_in_either_part() {
        assert_eq!(
            parse_symbol(r#""Cust ""Main"" Rec"."Name""""#),
            ("Cust \"Main\" Rec".to_string(), Some("Name\"".to_string()))
        );
    }

    #[test]
    fn qualified_impact_resolves_each_local_and_parameter_at_its_use() {
        let ws = workspace_with_files(vec![
            (
                "/proj/Sales.al",
                r#"table 50100 "Sales Line" { fields { field(1; "Unit Cost"; Decimal) {} } }"#,
            ),
            (
                "/proj/Purchase.al",
                r#"table 50101 "Purchase Line" { fields { field(1; "Unit Cost"; Decimal) {} } }"#,
            ),
            (
                "/proj/Mixed.al",
                r#"codeunit 50110 Mixed {
                procedure Sales()
                var "Line Buffer": Record "Sales Line";
                begin Message('%1', "Line Buffer"."Unit Cost"); end;
                procedure Purch("Line Buffer": Record "Purchase Line")
                begin "Line Buffer"."Unit Cost" := 42; end;
            }"#,
            ),
            (
                "/proj/Purch.al",
                r#"codeunit 50111 Purchases {
                var Line: Record "Sales Line";
                procedure UpdateCost(Line: Record "Purchase Line")
                begin Line.Validate("Unit Cost", 1); end;
            }"#,
            ),
            (
                "/proj/Noise.al",
                r#"codeunit 50112 Noise {
                procedure Log()
                begin
                    // Line."Unit Cost"
                    Message('Line."Unit Cost"');
                end;
            }"#,
            ),
        ]);
        let sales = impact(&ws, r#""Sales Line"."Unit Cost""#).unwrap();
        assert_eq!(sales.len(), 2, "{sales:?}");
        assert_eq!(types_of(&sales, "Sales Line"), [ImpactType::Declares]);
        assert_eq!(types_of(&sales, "Mixed"), [ImpactType::Read]);
        assert!(sales.iter().all(|r| r.confidence == ImpactConfidence::High));

        let purchase = impact(&ws, r#""Purchase Line"."Unit Cost""#).unwrap();
        assert_eq!(purchase.len(), 3, "{purchase:?}");
        assert_eq!(types_of(&purchase, "Purchase Line"), [ImpactType::Declares]);
        assert_eq!(types_of(&purchase, "Mixed"), [ImpactType::Write]);
        assert_eq!(types_of(&purchase, "Purchases"), [ImpactType::Write]);
        assert!(purchase
            .iter()
            .all(|r| r.confidence == ImpactConfidence::High));
    }

    #[test]
    fn table_no_on_run_write_outranks_a_bound_read() {
        for statement in [
            "Rec.Name := C.Name;",
            "Rec. /* destination */ Name := C.Name;",
            "Rec /* receiver */ .Name := C.Name;",
            "Rec // receiver\n . // destination\n Name := C.Name;",
            "Rec./* one */ /* two */ Name /* assignment */ := C.Name;",
            "Rec. /* method */ Validate /* call */ ( /* field */ Name, C.Name);",
        ] {
            let source = format!(
                r#"codeunit 50100 CopyCustomer
{{
    TableNo = Customer;
    trigger OnRun()
    var
        C: Record Customer;
    begin
        {statement}
    end;
}}"#
            );
            let ws = workspace_with_files(vec![("/proj/CopyCustomer.al", &source)]);
            let results = impact(&ws, "Customer.Name").unwrap();
            assert_eq!(results.len(), 1, "{statement}: {results:?}");
            assert_eq!(results[0].name, "CopyCustomer");
            assert_eq!(results[0].impact_type, ImpactType::Write, "{statement}");
            assert_eq!(results[0].confidence, ImpactConfidence::High, "{statement}");
        }
    }

    #[test]
    fn quoted_calls_exclude_other_declarations_but_keep_unknown_receivers() {
        let ws = workspace_with_files(vec![
            (
                "/proj/Sales.al",
                r#"codeunit 50120 "Sales Service" { procedure "Post Line"() begin end; }"#,
            ),
            (
                "/proj/Purchase.al",
                r#"codeunit 50121 "Purchase Service" { procedure "Post Line"() begin end; }"#,
            ),
            (
                "/proj/Posting.al",
                r#"codeunit 50114 Posting {
                procedure DoSales("Post ""My"" Doc": Codeunit "Sales Service")
                begin "Post ""My"" Doc"."Post Line"(); end;
            }"#,
            ),
            (
                "/proj/Unknown.al",
                r#"codeunit 50115 Unknown {
                procedure RunIt()
                begin Service."Post Line"(); end;
            }"#,
            ),
        ]);
        let sales = impact(&ws, r#""Sales Service"."Post Line""#).unwrap();
        assert_eq!(sales.len(), 3, "{sales:?}");
        assert_eq!(types_of(&sales, "Posting"), [ImpactType::Call]);
        assert!(sales
            .iter()
            .any(|r| r.name == "Posting" && r.confidence == ImpactConfidence::High));
        let purchase = impact(&ws, r#""Purchase Service"."Post Line""#).unwrap();
        assert_eq!(purchase.len(), 2, "{purchase:?}");
        assert_eq!(
            types_of(&purchase, "Purchase Service"),
            [ImpactType::Declares]
        );
        assert!(purchase
            .iter()
            .any(|r| r.name == "Unknown" && r.confidence == ImpactConfidence::Low));
    }

    const LOYALTY_MGT: &str = r#"codeunit 50101 "Loyalty Mgt"
{
    procedure SetTier(var Cust: Record Customer; Tier: Code[10])
    begin
        Cust."Loyalty Tier" := Tier;
    end;

    procedure Promote(var Cust: Record Customer)
    begin
        SetTier(Cust, 'GOLD');
    end;
}
"#;

    const LOYALTY_TEST: &str = r#"codeunit 50110 "Loyalty Test"
{
    procedure Check()
    var
        Cust: Record Customer;
        Mgt: Codeunit "Loyalty Mgt";
    begin
        Mgt.SetTier(Cust, 'GOLD');
        if Cust."Loyalty Tier" <> 'GOLD' then
            Error('');
    end;
}
"#;

    fn types_of(results: &[ImpactEntry], name: &str) -> Vec<ImpactType> {
        let mut types: Vec<ImpactType> = results
            .iter()
            .filter(|entry| entry.name == name)
            .map(|entry| entry.impact_type)
            .collect();
        types.sort_by_key(|t| format!("{t:?}"));
        types
    }

    /// Every consumer used to be `read`: a call, an assignment and a
    /// comparison looked the same.
    #[test]
    fn impact_says_whether_a_consumer_calls_writes_or_reads() {
        let ws = workspace_with_files(vec![
            (
                "/proj/CustExt.al",
                r#"tableextension 50100 "Cust Ext" extends Customer
{
    fields
    {
        field(50100; "Loyalty Tier"; Code[10]) { }
    }
}
"#,
            ),
            ("/proj/Mgt.al", LOYALTY_MGT),
            ("/proj/Test.al", LOYALTY_TEST),
        ]);
        ws.symbols.add_entries(&[make_table(18, "Customer")]);

        let field = impact(&ws, "Customer.\"Loyalty Tier\"").unwrap();
        assert_eq!(types_of(&field, "Cust Ext"), vec![ImpactType::Declares]);
        assert_eq!(types_of(&field, "Loyalty Mgt"), vec![ImpactType::Write]);
        assert_eq!(types_of(&field, "Loyalty Test"), vec![ImpactType::Read]);

        let procedure = impact(&ws, "\"Loyalty Mgt\".SetTier").unwrap();
        assert_eq!(types_of(&procedure, "Loyalty Test"), vec![ImpactType::Call]);
        // The internal call from Promote is reported beside the declaration.
        assert_eq!(
            types_of(&procedure, "Loyalty Mgt"),
            vec![ImpactType::Call, ImpactType::Declares]
        );
    }

    /// `Validate` is the usual write and `SetRange` a filter; both name the
    /// field as an argument, so there was no receiver to bind and the rows
    /// came out as low-confidence reads.
    #[test]
    fn a_field_passed_to_validate_or_setrange_is_a_bound_write_or_filter() {
        let ws = workspace_with_files(vec![
            (
                "/proj/Validator.al",
                r#"codeunit 50120 Validator
{
    procedure Run(var Cust: Record Customer)
    begin
        Cust.Validate("Loyalty Tier", 'GOLD');
    end;
}
"#,
            ),
            (
                "/proj/Filterer.al",
                r#"codeunit 50121 Filterer
{
    procedure Run()
    var
        Cust: Record Customer;
    begin
        Cust.SetRange("Loyalty Tier", 'GOLD');
    end;
}
"#,
            ),
        ]);
        ws.symbols.add_entries(&[make_table(18, "Customer")]);
        let results = impact(&ws, "Customer.\"Loyalty Tier\"").unwrap();
        for (name, expected) in [
            ("Validator", ImpactType::Write),
            ("Filterer", ImpactType::Filter),
        ] {
            let row = results
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("{name} missing: {results:?}"));
            assert_eq!(row.impact_type, expected, "{name}");
            assert_eq!(row.confidence, ImpactConfidence::High, "{name}: {row:?}");
        }
    }

    /// The declaration is not a use: `procedure SetTier(` is followed by `(`
    /// like a call, and `field(50100; "Loyalty Tier"; ...)` names the field.
    #[test]
    fn a_declaring_object_that_does_not_use_its_member_only_declares_it() {
        let ws = workspace_with_files(vec![
            (
                "/proj/CustExt.al",
                "tableextension 50100 \"Cust Ext\" extends Customer\n{\n    fields\n    {\n        field(50100; \"Loyalty Tier\"; Code[10]) { }\n    }\n}\n",
            ),
            (
                "/proj/Mgt.al",
                "codeunit 50101 \"Loyalty Mgt\"\n{\n    procedure SetTier(Tier: Code[10])\n    begin\n    end;\n}\n",
            ),
        ]);
        ws.symbols.add_entries(&[make_table(18, "Customer")]);
        let field = impact(&ws, "Customer.\"Loyalty Tier\"").unwrap();
        assert_eq!(types_of(&field, "Cust Ext"), vec![ImpactType::Declares]);
        let procedure = impact(&ws, "\"Loyalty Mgt\".SetTier").unwrap();
        assert_eq!(
            types_of(&procedure, "Loyalty Mgt"),
            vec![ImpactType::Declares]
        );
    }

    /// A member query listed no package page or extension at all once the
    /// object-level rows were limited to object queries.
    #[test]
    fn a_member_query_lists_package_pages_on_the_table_as_possible_consumers() {
        let ws = workspace_with_files(Vec::new());
        let mut page = SymbolEntry {
            kind: ObjectKind::Page,
            id: 22,
            name: "Customer List".to_string(),
            package: "Base Application".to_string(),
            ..Default::default()
        };
        page.properties = vec![al_symbols::PropertyValue {
            name: "SourceTable".to_string(),
            value: "Customer".to_string(),
        }];
        ws.symbols.add_entries(&[make_table(18, "Customer"), page]);
        let results = impact(&ws, "Customer.\"Credit Limit (LCY)\"").unwrap();
        let row = results
            .iter()
            .find(|entry| entry.name == "Customer List")
            .unwrap_or_else(|| panic!("package page missing: {results:?}"));
        assert_eq!(row.impact_type, ImpactType::Display);
        assert_eq!(row.confidence, ImpactConfidence::Low);
        assert!(row.note.is_some());
    }

    #[test]
    fn a_table_field_name_is_recognised_as_its_declaration() {
        let text = "field(50100; \"Loyalty Tier\"; Code[10])";
        let name = text.find('"').unwrap();
        assert!(is_field_declaration_name(text, name));
        let control = "field(\"Loyalty Tier\"; Rec.\"Loyalty Tier\")";
        assert!(!is_field_declaration_name(
            control,
            control.find('"').unwrap()
        ));
    }

    #[test]
    fn an_object_row_is_dropped_when_a_row_names_its_procedure() {
        let row = |proc: Option<&str>| ImpactEntry {
            kind: ObjectKind::Codeunit,
            id: 50100,
            name: "Cust Subs".into(),
            proc: proc.map(Into::into),
            field: None,
            impact_type: ImpactType::Read,
            package: None,
            confidence: ImpactConfidence::High,
            note: None,
        };
        let mut rows = vec![
            row(Some("OnInsert")),
            row(None),
            row(Some("OnInsert")),
            row(None),
        ];
        sort_and_dedupe(&mut rows);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].proc.as_deref(), Some("OnInsert"));

        // An extension's header names the table, which the source scan
        // reads as a `read` beside its `extends` row.
        let mut extends = row(None);
        extends.impact_type = ImpactType::Extends;
        let mut rows = vec![extends, row(None)];
        sort_and_dedupe(&mut rows);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].impact_type, ImpactType::Extends);
    }

    fn workspace_with_files(files: Vec<(&str, &str)>) -> Workspace {
        let ws = Workspace::new();
        for (name, content) in files {
            ws.file_index
                .add_file(PathBuf::from(name), content.to_string());
        }
        ws
    }

    fn make_table(id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Table,
            id,
            name: name.to_string(),
            package: "Base".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        }
    }

    fn make_page_for_table(id: i32, name: &str, source_table: &str) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Page,
            id,
            name: name.to_string(),
            package: "Base".to_string(),
            properties: vec![PropertyValue {
                name: "SourceTable".to_string(),
                value: source_table.to_string(),
            }],
            ..Default::default()
        }
    }

    fn make_table_ext(id: i32, name: &str, extends: &str) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::TableExtension,
            id,
            name: name.to_string(),
            extends: Some(extends.to_string()),
            package: "ExtPkg".to_string(),
            ..Default::default()
        }
    }

    /// The member and object scans walk `SymbolIndex::all_entries`, whose
    /// order is the iteration order of a `DashMap` and differs between two
    /// indexes over the same entries. Two daemon starts gave the same rows in
    /// a different order.
    #[test]
    fn impact_rows_come_back_in_one_order_from_every_build() {
        let mut entries = vec![make_table(18, "Customer")];
        for id in 0..30 {
            entries.push(make_page_for_table(
                100 + id,
                &format!("Page {id:02}"),
                "Customer",
            ));
            entries.push(make_table_ext(
                200 + id,
                &format!("Ext {id:02}"),
                "Customer",
            ));
            entries.push(SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 300 + id,
                name: format!("Codeunit {id:02}"),
                package: format!("Pkg {}", id % 3),
                methods: vec![MethodSymbol {
                    name: "Post".to_string(),
                    parameters: vec![ParameterSymbol {
                        name: "Cust".to_string(),
                        type_name: "Record Customer".to_string(),
                        is_var: true,
                    }],
                    return_type: None,
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
                ..Default::default()
            });
        }
        let rows = |entries: &[SymbolEntry], symbol: &str| -> Vec<String> {
            let ws = workspace_with_files(vec![
                ("/proj/Mgt.al", LOYALTY_MGT),
                ("/proj/Test.al", LOYALTY_TEST),
            ]);
            ws.symbols.add_entries(entries);
            impact(&ws, symbol)
                .unwrap()
                .iter()
                .map(|row| serde_json::to_string(row).unwrap())
                .collect()
        };
        let reversed: Vec<SymbolEntry> = entries.iter().rev().cloned().collect();
        for symbol in ["Customer", "Customer.\"No.\""] {
            let first = rows(&entries, symbol);
            assert!(first.len() > 30, "{symbol}: {first:#?}");
            for _ in 0..3 {
                assert_eq!(rows(&entries, symbol), first, "{symbol}");
                assert_eq!(rows(&reversed, symbol), first, "{symbol}");
            }
        }
    }

    /// A file may declare several objects. A consumer reported by the
    /// workspace scan is the object the reference is in, not the file's first
    /// object, and the reference must not also be attributed to an object
    /// that does not contain it.
    #[test]
    fn a_workspace_consumer_in_the_second_object_of_a_file_names_that_object() {
        let ws = workspace_with_files(vec![(
            "/src/Pair.al",
            r#"codeunit 50100 "Ship Helper"
{
    procedure DoNothing()
    begin
    end;
}

codeunit 50101 "Ship Consumer"
{
    procedure Read()
    var
        Cust: Record Customer;
    begin
        Cust.Init();
    end;
}"#,
        )]);
        ws.symbols.add_entries(&[make_table(18, "Customer")]);

        let results = impact(&ws, "Customer").unwrap();
        let consumers: Vec<&str> = results
            .iter()
            .filter(|entry| entry.impact_type == ImpactType::Read)
            .map(|entry| entry.name.as_str())
            .collect();
        assert!(
            consumers.contains(&"Ship Consumer"),
            "the object holding the reference must be reported: {results:?}"
        );
        assert!(
            !consumers.contains(&"Ship Helper"),
            "an object with no reference must not be reported: {results:?}"
        );
    }

    #[test]
    fn impact_finds_extensions() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            make_table(18, "Customer"),
            make_table_ext(50100, "Cust Ext", "Customer"),
        ]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "Cust Ext" && r.impact_type == ImpactType::Extends),
            "Expected extension to be found. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_finds_page_source_table() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            make_table(18, "Customer"),
            make_page_for_table(21, "Customer Card", "Customer"),
        ]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "Customer Card" && r.impact_type == ImpactType::Display),
            "Expected page with SourceTable=Customer to be found. Got: {:?}",
            results
        );
    }

    /// A package stores the id of the source table, and lists the tables of
    /// report data items apart from the properties.
    #[test]
    fn impact_finds_packaged_pages_and_reports_on_a_table() {
        let ws = Workspace::new();
        let mut report = make_table(205, "Order Confirmation");
        report.kind = ObjectKind::Report;
        report.data_item_tables = vec!["Customer".to_string()];
        ws.symbols.add_entries(&[
            make_table(18, "Customer"),
            make_table(27, "Item"),
            make_page_for_table(22, "Customer List", "18"),
            make_page_for_table(31, "Item List", "27"),
            report,
        ]);

        let mut found: Vec<_> = impact(&ws, "Customer")
            .unwrap()
            .into_iter()
            .map(|entry| (entry.name, entry.impact_type))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));

        assert_eq!(
            found,
            [
                ("Customer List".to_string(), ImpactType::Display),
                ("Order Confirmation".to_string(), ImpactType::Read),
            ]
        );
    }

    #[test]
    fn impact_finds_workspace_references() {
        let ws = workspace_with_files(vec![(
            "/src/MyCodeunit.al",
            r#"codeunit 50100 "My Codeunit"
{
    procedure DoWork()
    var
        cust: Record Customer;
    begin
        cust.Get('10000');
    end;
}"#,
        )]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "My Codeunit" && r.impact_type == ImpactType::Read),
            "Expected workspace file referencing Customer. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_empty_for_unknown_symbol() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_table(18, "Customer")]);

        let results = impact(&ws, "NonexistentObject").unwrap();
        assert!(results.is_empty(), "Expected no results for unknown symbol");
    }

    /// A broken scratch file is skipped; incoherence still fails the query.
    #[test]
    fn impact_skips_malformed_files_but_rejects_an_incoherent_index() {
        let ws = workspace_with_files(vec![(
            "/src/Broken.al",
            "codeunit 50100 Broken { procedure Incomplete(",
        )]);
        assert!(
            impact(&ws, "Customer").is_ok(),
            "one unparsable file must not block impact analysis"
        );

        let ws = Workspace::new();
        ws.file_index.files.insert(
            PathBuf::from("/src/Ghost.al"),
            "codeunit 50100 Ghost { }".to_string(),
        );
        let error = impact(&ws, "Customer").unwrap_err();
        assert!(error.to_string().contains("incomplete workspace snapshot"));
        assert!(error.to_string().contains("Ghost.al"));
    }

    #[test]
    fn impact_parses_qualified_symbol() {
        let (obj, member) = parse_symbol("Customer.\"Credit Limit\"");
        assert_eq!(obj, "Customer");
        assert_eq!(member.as_deref(), Some("Credit Limit"));
    }

    #[test]
    fn impact_parses_unqualified_symbol() {
        let (obj, member) = parse_symbol("Customer");
        assert_eq!(obj, "Customer");
        assert!(member.is_none());
    }

    #[test]
    fn impact_extends_uses_targeted_lookup() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            make_table(18, "Customer"),
            make_table_ext(50100, "Cust Ext", "Customer"),
            make_table(27, "Item"),
            make_table_ext(50101, "Item Ext", "Item"),
        ]);

        let results = impact(&ws, "Customer").unwrap();

        let extends_results: Vec<_> = results
            .iter()
            .filter(|r| r.impact_type == ImpactType::Extends)
            .collect();
        assert_eq!(
            extends_results.len(),
            1,
            "Targeted lookup must only return extensions of Customer, not Item. Got: {:?}",
            extends_results
        );
        assert_eq!(extends_results[0].name, "Cust Ext");
    }

    #[test]
    fn impact_finds_table_relation() {
        let ws = Workspace::new();
        let mut sales_header = make_table(36, "Sales Header");
        sales_header.fields = vec![FieldSymbol {
            id: 2,
            name: "Sell-to Customer No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![PropertyValue {
                name: "TableRelation".to_string(),
                value: "Customer".to_string(),
            }],
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), sales_header]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results.iter().any(|r| r.name == "Sales Header"
                && r.field.as_deref() == Some("Sell-to Customer No.")
                && r.impact_type == ImpactType::Filter),
            "Expected TableRelation to Customer to be found. Got: {:?}",
            results
        );
    }

    /// A conditional `TableRelation` names one table per branch. Asking about
    /// any of them must find the field.
    #[test]
    fn impact_finds_every_branch_of_a_conditional_table_relation() {
        for target in ["Item", "Resource", "G/L Account"] {
            let ws = Workspace::new();
            let mut sales_line = make_table(37, "Sales Line");
            sales_line.fields = vec![FieldSymbol {
                id: 6,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![PropertyValue {
                    name: "TableRelation".to_string(),
                    value: r#"IF (Type=CONST(Item)) Item."No." ELSE IF (Type=CONST(Resource)) Resource."No." ELSE "G/L Account""#
                        .to_string(),
                }],
            }];
            ws.symbols
                .add_entries(&[make_table(27, target), sales_line]);

            let results = impact(&ws, target).unwrap();
            assert!(
                results.iter().any(|r| r.name == "Sales Line"
                    && r.field.as_deref() == Some("No.")
                    && r.impact_type == ImpactType::Filter),
                "{target} branch must be found. Got: {results:?}"
            );
        }
    }

    #[test]
    fn impact_table_relation_no_substring_false_positive() {
        let ws = Workspace::new();
        let mut sales_header = make_table(36, "Sales Header");
        sales_header.fields = vec![FieldSymbol {
            id: 2,
            name: "Bank No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![PropertyValue {
                name: "TableRelation".to_string(),
                value: "CustomerBank".to_string(),
            }],
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), sales_header]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            !results.iter().any(|r| r.impact_type == ImpactType::Filter),
            "TableRelation to CustomerBank must not match Customer. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_param_type_no_substring_false_positive() {
        let ws = Workspace::new();
        let mut codeunit = make_table(50100, "My Codeunit");
        codeunit.kind = ObjectKind::Codeunit;
        codeunit.fields = Vec::new();
        codeunit.methods = vec![MethodSymbol {
            name: "DoWork".to_string(),
            parameters: vec![ParameterSymbol {
                name: "rec".to_string(),
                type_name: "Record \"CustomerBank\"".to_string(),
                is_var: false,
            }],
            return_type: None,
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), codeunit]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            !results
                .iter()
                .any(|r| r.name == "My Codeunit" && r.impact_type == ImpactType::Read),
            "Record CustomerBank parameter must not match Customer. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_global_record_variable_is_found() {
        let ws = Workspace::new();
        let mut codeunit = make_table(50100, "My Codeunit");
        codeunit.kind = ObjectKind::Codeunit;
        codeunit.fields = Vec::new();
        codeunit.variables = vec![VariableSymbol {
            name: "Cust".to_string(),
            type_name: "Record Customer".to_string(),
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), codeunit]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "My Codeunit" && r.impact_type == ImpactType::Read),
            "global Record Customer variable must be reported as an impact. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_global_record_variable_no_substring_false_positive() {
        let ws = Workspace::new();
        let mut codeunit = make_table(50100, "My Codeunit");
        codeunit.kind = ObjectKind::Codeunit;
        codeunit.fields = Vec::new();
        codeunit.variables = vec![VariableSymbol {
            name: "Cust".to_string(),
            type_name: "Record \"CustomerBank\"".to_string(),
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), codeunit]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            !results.iter().any(|r| r.name == "My Codeunit"),
            "Record CustomerBank global must not match Customer. Got: {:?}",
            results
        );
    }

    /// A `Record Customer` parameter IS a real (object-scoped) impact.
    #[test]
    fn impact_param_type_exact_match_found() {
        let ws = Workspace::new();
        let mut codeunit = make_table(50100, "My Codeunit");
        codeunit.kind = ObjectKind::Codeunit;
        codeunit.fields = Vec::new();
        codeunit.methods = vec![MethodSymbol {
            name: "DoWork".to_string(),
            parameters: vec![ParameterSymbol {
                name: "rec".to_string(),
                type_name: "Record Customer".to_string(),
                is_var: false,
            }],
            return_type: None,
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), codeunit]);

        let results = impact(&ws, "Customer").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "My Codeunit" && r.impact_type == ImpactType::Read),
            "Record Customer parameter should be a Read impact. Got: {:?}",
            results
        );
    }

    /// Positive coverage: a member-scoped query finds matching EventSubscribers.
    #[test]
    fn impact_finds_event_subscriber() {
        let ws = Workspace::new();
        let mut subscriber = make_table(50100, "Cust Subscriber");
        subscriber.kind = ObjectKind::Codeunit;
        subscriber.fields = Vec::new();
        subscriber.methods = vec![MethodSymbol {
            name: "OnBeforePostHandler".to_string(),
            parameters: Vec::new(),
            return_type: None,
            attributes: vec![AttributeSymbol {
                name: "EventSubscriber".to_string(),
                arguments: vec![
                    "ObjectType::Table".to_string(),
                    "Database::Customer".to_string(),
                    "OnBeforePost".to_string(),
                ],
            }],
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), subscriber]);

        let results = impact(&ws, "Customer.OnBeforePost").unwrap();

        assert!(
            results
                .iter()
                .any(|r| r.name == "Cust Subscriber" && r.impact_type == ImpactType::Subscribe),
            "EventSubscriber to Customer::OnBeforePost should be found. Got: {:?}",
            results
        );
    }

    #[test]
    fn impact_member_query_ignores_unrelated_param_methods() {
        let ws = Workspace::new();
        let mut codeunit = make_table(50100, "My Codeunit");
        codeunit.kind = ObjectKind::Codeunit;
        codeunit.fields = Vec::new();
        codeunit.methods = vec![MethodSymbol {
            name: "Unrelated".to_string(),
            parameters: vec![ParameterSymbol {
                name: "rec".to_string(),
                type_name: "Record Customer".to_string(),
                is_var: false,
            }],
            return_type: None,
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        ws.symbols
            .add_entries(&[make_table(18, "Customer"), codeunit]);

        let results = impact(&ws, "Customer.OnBeforePost").unwrap();

        assert!(
            !results
                .iter()
                .any(|r| r.name == "My Codeunit" && r.impact_type == ImpactType::Read),
            "Member query must not report unrelated Record Customer params. Got: {:?}",
            results
        );
    }

    /// The field's declaring extension and the page that shows it were both
    /// reported as `Read` with `confidence: low`, so the agent could not tell
    /// the definition from a consumer, nor a real hit from a name collision.
    #[test]
    fn field_impact_separates_the_declaration_from_the_pages_that_show_it() {
        let ws = workspace_with_files(vec![
            (
                "/proj/ItemExt.TableExt.al",
                r#"tableextension 50100 "Item Ext" extends Item
{
    fields
    {
        field(50100; "Planning Category"; Code[20])
        {
            DataClassification = CustomerContent;
        }
    }
}
"#,
            ),
            (
                "/proj/ItemPlanning.Page.al",
                r#"page 50100 "Item Planning"
{
    SourceTable = Item;
    layout
    {
        area(content)
        {
            field("Planning Category"; Rec."Planning Category") { ApplicationArea = All; }
        }
    }
}
"#,
            ),
        ]);
        ws.symbols.add_entries(&[make_table(27, "Item")]);

        let results = impact(&ws, "Item.\"Planning Category\"").unwrap();

        let declaration = results
            .iter()
            .find(|entry| entry.name == "Item Ext")
            .expect("the declaring extension must be reported");
        assert_eq!(declaration.impact_type, ImpactType::Declares);

        let page = results
            .iter()
            .find(|entry| entry.name == "Item Planning")
            .expect("the page showing the field must be reported");
        assert_eq!(page.impact_type, ImpactType::Display);
        assert_eq!(
            page.confidence,
            ImpactConfidence::High,
            "Rec inside a page bound to the table resolves to it: {page:?}"
        );
        assert!(page.note.is_none());
    }

    #[test]
    fn a_page_on_another_table_stays_low_confidence() {
        let ws = workspace_with_files(vec![(
            "/proj/VendorCard.Page.al",
            r#"page 50101 "Vendor Planning"
{
    SourceTable = Vendor;
    layout
    {
        area(content)
        {
            field("Planning Category"; Rec."Planning Category") { ApplicationArea = All; }
        }
    }
}
"#,
        )]);
        ws.symbols.add_entries(&[make_table(27, "Item")]);

        let results = impact(&ws, "Item.\"Planning Category\"").unwrap();
        let page = results
            .iter()
            .find(|entry| entry.name == "Vendor Planning")
            .expect("the same-named field elsewhere is still reported");
        assert_eq!(page.confidence, ImpactConfidence::Low);
    }
}
