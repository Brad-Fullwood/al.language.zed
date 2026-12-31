//! Object composition: merging base objects with their extensions.
//!
//! In AL, extensions add fields, methods, controls, and enum values to
//! base objects. This module merges a base object with all applicable
//! extensions to produce a `ComposedObject`.

use al_syntax::IdentifierText;
use std::sync::Arc;

use super::index::{fold_name, SymbolIndex};
use super::model::{ComposedObject, ObjectKind, SymbolEntry};

/// Get a composed view of an object by merging the base with all extensions.
///
/// Returns `None` if no base object with the given kind and name is found.
///
/// **Cycle-safety invariant.** This function walks only the
/// direct `extends` relationship — it asks the index for `base` of kind X
/// and for every extension that extends `name`, then merges fields/methods/
/// controls/enum-values from each into a flat view. It does NOT recurse
/// through the extension's own `extends` chain (BC's extension model is
/// flat — a `TableExtension` extends a base `Table`, never another
/// `TableExtension`). Any future code that does start walking `extends`
/// chains must add a `visited: HashSet<(ObjectKind, String)>` parameter
/// or the daemon will infinitely recurse on a malformed package where a
/// `TableExtension Foo extends Bar` and `TableExtension Bar extends Foo`
/// reference each other.
pub fn get_composed(index: &SymbolIndex, kind: ObjectKind, name: &str) -> Option<ComposedObject> {
    if kind.is_extension() {
        return None;
    }

    // Find the base object — take Arc directly to avoid cloning the full
    // struct. When the same object exists both in a loaded package and in the
    // workspace (or in two packages), the choice must not depend on load
    // order: prefer the workspace declaration (it is what the user edits),
    // then fall back to a deterministic package ordering.
    let mut candidates: Vec<Arc<SymbolEntry>> = index
        .get_by_name(name)
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect();
    candidates.sort_by(|a, b| {
        let a_workspace = is_workspace_entry(a);
        let b_workspace = is_workspace_entry(b);
        b_workspace
            .cmp(&a_workspace)
            // Fold through the index's canonical helper so this tiebreak can
            // never disagree with the name-keyed maps it mirrors.
            .then_with(|| fold_name(&a.package).cmp(&fold_name(&b.package)))
            .then_with(|| a.id.cmp(&b.id))
    });
    let base: Arc<SymbolEntry> = candidates.into_iter().next()?;
    get_composed_for_base(index, base)
}

/// Compose one base entry with the extensions that apply to it.
///
/// [`get_composed`] keeps a single base per name. Callers that hold a specific
/// entry use this, so each package that declares the same object gets its own
/// extensions.
pub fn get_composed_for_base(
    index: &SymbolIndex,
    base: Arc<SymbolEntry>,
) -> Option<ComposedObject> {
    let kind = base.kind;
    if kind.is_extension() {
        return None;
    }

    // An extension that names its target app joins only an object of that
    // app. One without an id, or a base whose app id is unknown, matches by
    // name.
    let base_app_id = index
        .package_key_of(&base)
        .and_then(|key| key.strip_prefix("id:").map(|id| id.replace('-', "")));
    let extensions = index.get_extensions_of(&base.name);
    let relevant_extensions: Vec<Arc<SymbolEntry>> = extensions
        .into_iter()
        .filter(|ext| ext.kind.base_kind() == Some(kind))
        .filter(|ext| match (&ext.extends_app_id, &base_app_id) {
            (Some(target), Some(base)) => target == base,
            _ => true,
        })
        .collect();

    Some(compose(index, base, relevant_extensions))
}

/// Share the cached view unless a caller must omit an extension (for
/// instance, the editor uses live source for workspace extensions).
/// Reuse normal composition so field conflicts and bound enum types
/// stay consistent even after filtering.
pub fn with_visible_extensions(
    index: &SymbolIndex,
    entry: Arc<SymbolEntry>,
    visible: impl Fn(&SymbolEntry) -> bool,
) -> Arc<ComposedObject> {
    let Some(view) = index.get_composed_for_entry(&entry) else {
        return Arc::new(compose(index, entry, Vec::new()));
    };
    let Some(first) = view.extensions.iter().position(|ext| !visible(ext)) else {
        return view;
    };
    let mut extensions = view.extensions[..first].to_vec();
    extensions.extend(
        view.extensions[first + 1..]
            .iter()
            .filter(|ext| visible(ext))
            .cloned(),
    );
    Arc::new(compose(index, entry, extensions))
}

fn is_workspace_entry(entry: &SymbolEntry) -> bool {
    super::source_availability::is_workspace_package(&entry.package)
}

/// An app can publish two parameters named StageKind that come from different
/// dependencies. Bind by module and enum ID when composing the loaded packages,
/// before sorting fields or mixing in another extension's methods.
fn qualify_member_types(
    index: &SymbolIndex,
    entry: &SymbolEntry,
    fields: &mut [crate::model::FieldSymbol],
    methods: &mut [crate::model::MethodSymbol],
) {
    use crate::model::{DeclaredType, MemberType, SubtypeJson};
    let namespace_for = |sub: &SubtypeJson| {
        let owner = match &sub.module_id {
            Some(id) => {
                super::index::package_identity_key(&al_types::app_json::normalized_guid(id)?, "")
            }
            None => index.package_key_of(entry)?,
        };
        let declaration = index
            .get_by_id(ObjectKind::Enum, sub.id?)
            .into_iter()
            .find(|candidate| {
                !candidate.synthetic
                    && !candidate.namespace.is_empty()
                    && candidate.name.is_identifier(&sub.name)
                    && index
                        .package_key_of(candidate)
                        .is_some_and(|key| key == owner)
            })?;
        Some(std::borrow::Cow::Owned(declaration.namespace.clone()))
    };
    for external in &entry.external_types {
        let dest = match external.member {
            MemberType::Field(i) => fields.get_mut(i).map(|field| &mut field.type_name),
            MemberType::Return(i) => methods
                .get_mut(i)
                .and_then(|method| method.return_type.as_mut()),
            MemberType::Parameter(i, j) => methods
                .get_mut(i)
                .and_then(|method| method.parameters.get_mut(j))
                .map(|param| &mut param.type_name),
        };
        if let Some(dest) = dest {
            *dest = DeclaredType(&external.definition, &namespace_for).to_string();
        }
    }
}

/// Compose a base object with a set of extensions.
///
/// Takes `Arc<SymbolEntry>` for both base and extensions so the composed
/// struct can hold references without cloning the full symbol data.
fn compose(
    index: &SymbolIndex,
    base: Arc<SymbolEntry>,
    extensions: Vec<Arc<SymbolEntry>>,
) -> ComposedObject {
    let mut all_fields = Vec::with_capacity(base.fields.len());
    let mut all_methods = Vec::with_capacity(base.methods.len());
    let mut all_controls = Vec::with_capacity(base.controls.len());
    let mut all_enum_values = Vec::with_capacity(base.enum_values.len());

    for entry in std::iter::once(&base).chain(&extensions) {
        let start_field = all_fields.len();
        let start_method = all_methods.len();
        all_fields.extend(entry.fields.iter().cloned());
        all_methods.extend(entry.methods.iter().cloned());
        all_controls.extend(entry.controls.iter().cloned());
        all_enum_values.extend(entry.enum_values.iter().cloned());
        if !entry.external_types.is_empty() {
            qualify_member_types(
                index,
                entry,
                &mut all_fields[start_field..],
                &mut all_methods[start_method..],
            );
        }
    }

    all_fields.sort_by_key(|f| f.id);

    // An app may keep a Moved or Removed declaration for a field now
    // supplied by a different app. Prefer the replacement regardless of
    // load order. Keep unreplaced fields for diagnostics and navigation.
    // The stable ID sort still breaks ties between active declarations.
    {
        let retired: Vec<_> = all_fields
            .extract_if(.., |field| {
                field
                    .properties
                    .iter()
                    .any(crate::PropertyValue::is_unavailable)
            })
            .collect();
        let had_retired = !retired.is_empty();
        all_fields.extend(retired);
        let before = all_fields.len();
        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_names = std::collections::HashSet::new();
        all_fields.retain(|field| {
            let name = field.name.identifier_key();
            if seen_ids.contains(&field.id) || seen_names.contains(&name) {
                false
            } else {
                seen_ids.insert(field.id);
                seen_names.insert(name);
                true
            }
        });
        if had_retired {
            all_fields.sort_by_key(|f| f.id);
        }
        if all_fields.len() != before {
            tracing::warn!(
                base = %base.name,
                removed = before - all_fields.len(),
                "composition: dropped field(s) with duplicate id or name"
            );
        }
    }

    all_enum_values.sort_by_key(|v| v.ordinal);
    {
        let before = all_enum_values.len();
        let mut seen_ordinals = std::collections::HashSet::new();
        let mut seen_names = std::collections::HashSet::new();
        all_enum_values.retain(|value| {
            let name = value.name.identifier_key();
            if seen_ordinals.contains(&value.ordinal) || seen_names.contains(&name) {
                false
            } else {
                seen_ordinals.insert(value.ordinal);
                seen_names.insert(name);
                true
            }
        });
        if all_enum_values.len() != before {
            tracing::warn!(
                base = %base.name,
                removed = before - all_enum_values.len(),
                "composition: dropped enum value(s) with duplicate ordinal or name"
            );
        }
    }

    ComposedObject {
        base,
        extensions,
        all_fields,
        all_methods,
        all_controls,
        all_enum_values,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn make_table(
        id: i32,
        name: &str,
        fields: Vec<FieldSymbol>,
        methods: Vec<MethodSymbol>,
    ) -> SymbolEntry {
        SymbolEntry {
            synthetic: false,
            kind: ObjectKind::Table,
            id,
            name: name.to_string(),
            extends: None,
            extends_app_id: None,
            implements: Vec::new(),
            namespace: String::new(),
            package: "Base".to_string(),
            methods,
            fields,
            controls: Vec::new(),
            enum_values: Vec::new(),
            keys: Vec::new(),
            properties: Vec::new(),
            permissions: Vec::new(),
            variables: Vec::new(),
            data_item_tables: Vec::new(),
            external_types: Vec::new(),
        }
    }

    fn make_table_ext(
        id: i32,
        name: &str,
        extends: &str,
        fields: Vec<FieldSymbol>,
        methods: Vec<MethodSymbol>,
    ) -> SymbolEntry {
        SymbolEntry {
            synthetic: false,
            kind: ObjectKind::TableExtension,
            id,
            name: name.to_string(),
            extends: Some(extends.to_string()),
            extends_app_id: None,
            implements: Vec::new(),
            namespace: String::new(),
            package: "Extension".to_string(),
            methods,
            fields,
            controls: Vec::new(),
            enum_values: Vec::new(),
            keys: Vec::new(),
            properties: Vec::new(),
            permissions: Vec::new(),
            variables: Vec::new(),
            data_item_tables: Vec::new(),
            external_types: Vec::new(),
        }
    }

    fn make_enum(id: i32, name: &str, values: Vec<EnumValueSymbol>) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Enum,
            id,
            name: name.to_string(),
            package: "Base".to_string(),
            enum_values: values,
            ..Default::default()
        }
    }

    fn make_enum_ext(
        id: i32,
        name: &str,
        extends: &str,
        values: Vec<EnumValueSymbol>,
    ) -> SymbolEntry {
        SymbolEntry {
            synthetic: false,
            kind: ObjectKind::EnumExtension,
            id,
            name: name.to_string(),
            extends: Some(extends.to_string()),
            extends_app_id: None,
            implements: Vec::new(),
            namespace: String::new(),
            package: "Extension".to_string(),
            methods: Vec::new(),
            fields: Vec::new(),
            controls: Vec::new(),
            enum_values: values,
            keys: Vec::new(),
            properties: Vec::new(),
            permissions: Vec::new(),
            variables: Vec::new(),
            data_item_tables: Vec::new(),
            external_types: Vec::new(),
        }
    }

    #[test]
    fn compose_table_with_extensions() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(
                18,
                "Customer",
                vec![
                    FieldSymbol {
                        id: 1,
                        name: "No.".into(),
                        type_name: "Code".into(),
                        properties: vec![],
                    },
                    FieldSymbol {
                        id: 2,
                        name: "Name".into(),
                        type_name: "Text".into(),
                        properties: vec![],
                    },
                ],
                vec![MethodSymbol {
                    name: "GetFullName".into(),
                    parameters: Vec::new(),
                    return_type: Some("Text".into()),
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
            ),
            make_table_ext(
                50100,
                "Cust Ext 1",
                "Customer",
                vec![FieldSymbol {
                    id: 50100,
                    name: "Custom Field".into(),
                    type_name: "Boolean".into(),
                    properties: vec![],
                }],
                vec![MethodSymbol {
                    name: "GetCustomValue".into(),
                    parameters: Vec::new(),
                    return_type: Some("Boolean".into()),
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
            ),
            make_table_ext(
                50101,
                "Cust Ext 2",
                "Customer",
                vec![FieldSymbol {
                    id: 50101,
                    name: "Another Field".into(),
                    type_name: "Integer".into(),
                    properties: vec![],
                }],
                Vec::new(),
            ),
        ]);

        let composed = get_composed(&index, ObjectKind::Table, "Customer").unwrap();
        assert_eq!(composed.base.name, "Customer");
        assert_eq!(composed.extensions.len(), 2);
        assert_eq!(composed.all_fields.len(), 4);
        assert_eq!(composed.all_fields[0].id, 1);
        assert_eq!(composed.all_fields[3].id, 50101);
        assert_eq!(composed.all_methods.len(), 2);
    }

    #[test]
    fn compose_deduplicates_fields_with_same_id_and_name() {
        // Two extensions both add a field with id 50100 / name "Custom Field"
        // (malformed package / validation bypass). The composed view must show
        // it once, not twice, so completions/hover don't double-list it.
        let index = SymbolIndex::new();
        let dup = || FieldSymbol {
            id: 50100,
            name: "Custom Field".into(),
            type_name: "Boolean".into(),
            properties: vec![],
        };
        index.add_entries(&[
            make_table(
                18,
                "Customer",
                vec![FieldSymbol {
                    id: 1,
                    name: "No.".into(),
                    type_name: "Code".into(),
                    properties: vec![],
                }],
                Vec::new(),
            ),
            make_table_ext(50100, "Cust Ext A", "Customer", vec![dup()], Vec::new()),
            make_table_ext(50101, "Cust Ext B", "Customer", vec![dup()], Vec::new()),
        ]);

        let composed = get_composed(&index, ObjectKind::Table, "Customer").unwrap();
        assert_eq!(composed.all_fields.len(), 2);
        let custom_count = composed.all_fields.iter().filter(|f| f.id == 50100).count();
        assert_eq!(custom_count, 1, "duplicate field id must appear once");
    }

    #[test]
    fn live_field_replaces_a_retired_declaration_regardless_of_id_or_order() {
        let field = |id, name: &str, state: Option<&str>| FieldSymbol {
            id,
            name: name.into(),
            type_name: if state.is_some() { "Date" } else { "Code[20]" }.into(),
            properties: state
                .into_iter()
                .map(|state| PropertyValue {
                    name: "ObsoleteState".into(),
                    value: state.into(),
                })
                .collect(),
        };
        let base = make_table(
            18,
            "Customer",
            vec![
                field(1, "Code", Some("Moved")),
                field(2, "Legacy", Some("Removed")),
                field(3, "Deleted", Some("Removed")),
                field(4, "Keep", None),
            ],
            Vec::new(),
        );
        let extension = make_table_ext(
            50101,
            "Shipping",
            "Customer",
            vec![
                field(5, "CODE", None),
                field(2, "Shipping Code", None),
                field(4, "Old Keep", Some("Moved")),
            ],
            Vec::new(),
        );
        let index = SymbolIndex::new();
        index.add_entries(&[base, extension]);
        let composed = get_composed(&index, ObjectKind::Table, "Customer").unwrap();
        let fields: Vec<_> = composed
            .all_fields
            .iter()
            .map(|f| (f.id, f.name.as_str(), f.type_name.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                (2, "Shipping Code", "Code[20]"),
                (3, "Deleted", "Date"),
                (4, "Keep", "Code[20]"),
                (5, "CODE", "Code[20]"),
            ]
        );
    }

    #[test]
    fn compose_rejects_conflicting_field_ids_and_names_independently() {
        let index = SymbolIndex::new();
        let field = |id, name: &str| FieldSymbol {
            id,
            name: name.into(),
            type_name: "Text".into(),
            properties: vec![],
        };
        index.add_entries(&[
            make_table(18, "Customer", vec![field(1, "No.")], Vec::new()),
            make_table_ext(
                50_100,
                "Conflict A",
                "Customer",
                vec![field(1, "Different Name")],
                Vec::new(),
            ),
            make_table_ext(
                50_101,
                "Conflict B",
                "Customer",
                vec![field(50_100, "No.")],
                Vec::new(),
            ),
            make_table_ext(
                50_102,
                "Valid",
                "Customer",
                vec![field(50_100, "Valid Field")],
                Vec::new(),
            ),
        ]);

        let composed = get_composed(&index, ObjectKind::Table, "Customer").unwrap();
        assert_eq!(composed.all_fields.len(), 2);
        assert_eq!(composed.all_fields[0].name, "No.");
        assert_eq!(composed.all_fields[1].name, "Valid Field");
    }

    #[test]
    fn compose_keeps_distinct_ids() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(
                18,
                "Vendor",
                vec![FieldSymbol {
                    id: 1,
                    name: "No.".into(),
                    type_name: "Code".into(),
                    properties: vec![],
                }],
                Vec::new(),
            ),
            make_table_ext(
                50200,
                "Vend Ext",
                "Vendor",
                vec![
                    FieldSymbol {
                        id: 50200,
                        name: "A".into(),
                        type_name: "Integer".into(),
                        properties: vec![],
                    },
                    FieldSymbol {
                        id: 50201,
                        name: "B".into(),
                        type_name: "Integer".into(),
                        properties: vec![],
                    },
                ],
                Vec::new(),
            ),
        ]);
        let composed = get_composed(&index, ObjectKind::Table, "Vendor").unwrap();
        assert_eq!(composed.all_fields.len(), 3);
    }

    #[test]
    fn compose_enum_with_extension() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_enum(
                50100,
                "Status",
                vec![
                    EnumValueSymbol {
                        is_obsolete: false,
                        ordinal: 0,
                        name: "Open".into(),
                    },
                    EnumValueSymbol {
                        is_obsolete: false,
                        ordinal: 1,
                        name: "Released".into(),
                    },
                ],
            ),
            make_enum_ext(
                50100,
                "Status Ext",
                "Status",
                vec![EnumValueSymbol {
                    is_obsolete: false,
                    ordinal: 10,
                    name: "Custom".into(),
                }],
            ),
        ]);

        let composed = get_composed(&index, ObjectKind::Enum, "Status").unwrap();
        assert_eq!(composed.all_enum_values.len(), 3);
        assert_eq!(composed.all_enum_values[0].ordinal, 0);
        assert_eq!(composed.all_enum_values[2].ordinal, 10);
    }

    #[test]
    fn compose_deduplicates_enum_ordinals_and_names() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_enum(
                50_100,
                "Status",
                vec![EnumValueSymbol {
                    is_obsolete: false,
                    ordinal: 0,
                    name: "Open".into(),
                }],
            ),
            make_enum_ext(
                50_101,
                "Status Ext",
                "Status",
                vec![
                    EnumValueSymbol {
                        is_obsolete: false,
                        ordinal: 0,
                        name: "Duplicate Ordinal".into(),
                    },
                    EnumValueSymbol {
                        is_obsolete: false,
                        ordinal: 10,
                        name: "open".into(),
                    },
                    EnumValueSymbol {
                        is_obsolete: false,
                        ordinal: 11,
                        name: "Closed".into(),
                    },
                ],
            ),
        ]);

        let composed = get_composed(&index, ObjectKind::Enum, "Status").unwrap();
        assert_eq!(composed.all_enum_values.len(), 2);
        assert_eq!(composed.all_enum_values[0].name, "Open");
        assert_eq!(composed.all_enum_values[1].name, "Closed");
    }

    /// Collects everything a `tracing_subscriber::fmt` subscriber writes.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Runs `f` under a capturing subscriber and returns everything it wrote.
    ///
    /// `tracing` caches each call site's `Interest` once for the whole
    /// process: the first time a given `tracing::warn!` call site is hit,
    /// the result is cached and later calls skip the check. In a parallel
    /// test binary, another test can hit the same call site with no
    /// subscriber active at all and cache "never interested" for good
    /// before this test runs, which drops the warning even though a real
    /// subscriber is now listening. `rebuild_interest_cache` forces a fresh
    /// evaluation against the subscriber this call just installed, so the
    /// result does not depend on what any other test hit first.
    fn log_of(f: impl FnOnce()) -> String {
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        f();
        drop(_guard);
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn compose_warns_only_when_a_field_is_actually_dropped() {
        let dup = || FieldSymbol {
            id: 50100,
            name: "Custom Field".into(),
            type_name: "Boolean".into(),
            properties: vec![],
        };
        let base = make_table(
            18,
            "Customer",
            vec![FieldSymbol {
                id: 1,
                name: "No.".into(),
                type_name: "Code".into(),
                properties: vec![],
            }],
            Vec::new(),
        );
        let ext_a = make_table_ext(50100, "Cust Ext A", "Customer", vec![dup()], Vec::new());
        let ext_b = make_table_ext(50101, "Cust Ext B", "Customer", vec![dup()], Vec::new());

        let with_dup = log_of(|| {
            let _ = compose(
                &SymbolIndex::new(),
                Arc::new(base.clone()),
                vec![Arc::new(ext_a.clone()), Arc::new(ext_b)],
            );
        });
        assert!(
            with_dup.contains("WARN") && with_dup.contains("dropped field"),
            "a dropped duplicate field must be logged: {with_dup}"
        );

        let without_dup = log_of(|| {
            let _ = compose(&SymbolIndex::new(), Arc::new(base), vec![Arc::new(ext_a)]);
        });
        assert!(
            without_dup.is_empty(),
            "no field was dropped, so nothing should be logged: {without_dup}"
        );
    }

    #[test]
    fn compose_warns_only_when_an_enum_value_is_actually_dropped() {
        let base = make_enum(
            50_100,
            "Status",
            vec![EnumValueSymbol {
                is_obsolete: false,
                ordinal: 0,
                name: "Open".into(),
            }],
        );
        let dup_ext = make_enum_ext(
            50_101,
            "Status Ext",
            "Status",
            vec![EnumValueSymbol {
                is_obsolete: false,
                ordinal: 0,
                name: "Duplicate Ordinal".into(),
            }],
        );
        let clean_ext = make_enum_ext(
            50_102,
            "Status Ext 2",
            "Status",
            vec![EnumValueSymbol {
                is_obsolete: false,
                ordinal: 10,
                name: "Closed".into(),
            }],
        );

        let with_dup = log_of(|| {
            let _ = compose(
                &SymbolIndex::new(),
                Arc::new(base.clone()),
                vec![Arc::new(dup_ext)],
            );
        });
        assert!(
            with_dup.contains("WARN") && with_dup.contains("dropped enum value"),
            "a dropped duplicate enum value must be logged: {with_dup}"
        );

        let without_dup = log_of(|| {
            let _ = compose(
                &SymbolIndex::new(),
                Arc::new(base),
                vec![Arc::new(clean_ext)],
            );
        });
        assert!(
            without_dup.is_empty(),
            "no enum value was dropped, so nothing should be logged: {without_dup}"
        );
    }

    #[test]
    fn compose_nonexistent_returns_none() {
        let index = SymbolIndex::new();
        assert!(get_composed(&index, ObjectKind::Table, "Nonexistent").is_none());
    }

    #[test]
    fn compose_extension_kind_returns_none() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_table_ext(
            50100,
            "Ext",
            "Customer",
            Vec::new(),
            Vec::new(),
        )]);
        assert!(get_composed(&index, ObjectKind::TableExtension, "Ext").is_none());
    }

    #[test]
    fn compose_no_extensions() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_table(
            50100,
            "Standalone",
            vec![FieldSymbol {
                id: 1,
                name: "F1".into(),
                type_name: "Text".into(),
                properties: vec![],
            }],
            Vec::new(),
        )]);

        let composed = get_composed(&index, ObjectKind::Table, "Standalone").unwrap();
        assert!(composed.extensions.is_empty());
        assert_eq!(composed.all_fields.len(), 1);
    }

    #[test]
    fn cached_composed_returns_same_arc() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(
                18,
                "Customer",
                vec![FieldSymbol {
                    id: 1,
                    name: "No.".into(),
                    type_name: "Code".into(),
                    properties: vec![],
                }],
                Vec::new(),
            ),
            make_table_ext(
                50100,
                "Ext1",
                "Customer",
                vec![FieldSymbol {
                    id: 50100,
                    name: "Custom".into(),
                    type_name: "Boolean".into(),
                    properties: vec![],
                }],
                Vec::new(),
            ),
        ]);

        let a = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        let b = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn invalidate_composed_clears_cache() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_table(
            18,
            "Customer",
            vec![FieldSymbol {
                id: 1,
                name: "No.".into(),
                type_name: "Code".into(),
                properties: vec![],
            }],
            Vec::new(),
        )]);

        let a = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        index.invalidate_composed("Customer");
        let b = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(a.base.name, b.base.name);
    }

    #[test]
    fn invalidate_all_composed_clears_everything() {
        let index = SymbolIndex::new();
        index.add_entries(&[
            make_table(18, "Customer", Vec::new(), Vec::new()),
            make_table(27, "Item", Vec::new(), Vec::new()),
        ]);

        let _a = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        let _b = index
            .get_composed_cached(ObjectKind::Table, "Item")
            .unwrap();
        assert!(!index.is_composed_cache_empty());

        index.invalidate_all_composed();
        assert!(index.is_composed_cache_empty());
    }

    #[test]
    fn composed_many_extensions_under_5ms() {
        let index = SymbolIndex::new();

        let mut entries = vec![make_table(
            18,
            "Customer",
            vec![
                FieldSymbol {
                    id: 1,
                    name: "No.".into(),
                    type_name: "Code".into(),
                    properties: vec![],
                },
                FieldSymbol {
                    id: 2,
                    name: "Name".into(),
                    type_name: "Text".into(),
                    properties: vec![],
                },
            ],
            vec![MethodSymbol {
                name: "GetBalance".into(),
                parameters: Vec::new(),
                return_type: Some("Decimal".into()),
                attributes: Vec::new(),
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
        )];

        for i in 0..15 {
            entries.push(make_table_ext(
                50100 + i,
                &format!("Ext{i}"),
                "Customer",
                vec![FieldSymbol {
                    id: 50100 + i,
                    name: format!("Field{i}"),
                    type_name: "Text".into(),
                    properties: vec![],
                }],
                vec![MethodSymbol {
                    name: format!("Method{i}"),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
            ));
        }
        index.add_entries(&entries);

        let start = std::time::Instant::now();
        let composed = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        let cold_elapsed = start.elapsed();

        assert_eq!(composed.all_fields.len(), 17); // 2 base + 15 ext
        assert_eq!(composed.all_methods.len(), 16); // 1 base + 15 ext
        assert_eq!(composed.extensions.len(), 15);
        assert!(
            cold_elapsed.as_millis() < 5,
            "Cold compose took {}ms",
            cold_elapsed.as_millis()
        );

        let start = std::time::Instant::now();
        let _cached = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        let warm_elapsed = start.elapsed();
        assert!(
            warm_elapsed.as_micros() < 100,
            "Warm compose took {}µs",
            warm_elapsed.as_micros()
        );
    }

    /// When the same object exists both in a package and in the workspace,
    /// the composed base must be the workspace declaration regardless of the
    /// order the two were registered in.
    #[test]
    fn extension_composes_into_target_app_only() {
        let index = SymbolIndex::new();
        let table = |package: &str| SymbolEntry {
            package: package.to_string(),
            ..make_table(50100, "Setup", Vec::new(), Vec::new())
        };
        index.add_entries_owned_with_key(
            vec![table("App A")],
            Some("id:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string()),
        );
        index.add_entries_owned_with_key(
            vec![table("App B")],
            Some("id:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".to_string()),
        );
        index.add_entries_owned_with_key(
            vec![SymbolEntry {
                kind: ObjectKind::TableExtension,
                id: 50100,
                name: "X".to_string(),
                extends: Some("Setup".to_string()),
                extends_app_id: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
                package: "App C".to_string(),
                ..Default::default()
            }],
            Some("id:cccccccc-cccc-cccc-cccc-cccccccccccc".to_string()),
        );

        let composed = get_composed(&index, ObjectKind::Table, "Setup").unwrap();
        assert_eq!(composed.base.package, "App A");
        assert!(
            composed.extensions.is_empty(),
            "X targets App B's Setup: {:?}",
            composed.extensions
        );
    }

    #[test]
    fn same_named_bases_compose_their_own_extensions() {
        let index = SymbolIndex::new();
        let setup = |package: &str, field: &str| SymbolEntry {
            package: package.to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: field.to_string(),
                type_name: "Text[10]".to_string(),
                properties: Vec::new(),
            }],
            ..make_table(50100, "Setup", Vec::new(), Vec::new())
        };
        index.add_entries_owned_with_key(
            vec![setup("App P1", "F1")],
            Some("id:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string()),
        );
        index.add_entries_owned_with_key(
            vec![setup("App P2", "F2")],
            Some("id:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".to_string()),
        );
        index.add_entries_owned_with_key(
            vec![SymbolEntry {
                kind: ObjectKind::TableExtension,
                id: 50101,
                name: "Setup Ext".to_string(),
                extends: Some("Setup".to_string()),
                extends_app_id: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
                fields: vec![FieldSymbol {
                    id: 2,
                    name: "X1".to_string(),
                    type_name: "Text[10]".to_string(),
                    properties: Vec::new(),
                }],
                package: "App X".to_string(),
                ..Default::default()
            }],
            Some("id:cccccccc-cccc-cccc-cccc-cccccccccccc".to_string()),
        );

        let base_in = |package: &str| {
            index
                .get_by_name("Setup")
                .into_iter()
                .find(|entry| entry.kind == ObjectKind::Table && entry.package == package)
                .unwrap()
        };
        let p1 = get_composed_for_base(&index, base_in("App P1")).unwrap();
        let p2 = get_composed_for_base(&index, base_in("App P2")).unwrap();

        let p1_fields: Vec<&str> = p1.all_fields.iter().map(|f| f.name.as_str()).collect();
        let p2_fields: Vec<&str> = p2.all_fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(p1_fields, ["F1", "X1"]);
        assert_eq!(p2_fields, ["F2"]);
    }

    #[test]
    fn base_choice_prefers_workspace_over_package_regardless_of_load_order() {
        for workspace_first in [true, false] {
            let index = SymbolIndex::new();
            let mut package_entry = make_table(18, "Customer", Vec::new(), Vec::new());
            package_entry.package = "Base Application".to_string();
            let mut workspace_entry = make_table(18, "Customer", Vec::new(), Vec::new());
            workspace_entry.package = "workspace".to_string();
            workspace_entry.methods = vec![MethodSymbol {
                name: "WorkspaceOnly".into(),
                parameters: Vec::new(),
                return_type: None,
                attributes: Vec::new(),
                is_local: false,
                is_internal: false,
                is_protected: false,
            }];

            if workspace_first {
                index.add_entries(&[workspace_entry, package_entry]);
            } else {
                index.add_entries(&[package_entry, workspace_entry]);
            }

            let composed = get_composed(&index, ObjectKind::Table, "Customer")
                .expect("composed view for duplicated object");
            assert_eq!(
                composed.base.package, "workspace",
                "workspace declaration must win (workspace_first={workspace_first})"
            );
            assert_eq!(composed.all_methods.len(), 1);
        }
    }

    /// Two packages declaring the same object must produce a deterministic
    /// base choice independent of registration order.
    #[test]
    fn base_choice_between_two_packages_is_deterministic() {
        for reversed in [false, true] {
            let index = SymbolIndex::new();
            let mut first = make_table(18, "Customer", Vec::new(), Vec::new());
            first.package = "Alpha Vendor".to_string();
            let mut second = make_table(18, "Customer", Vec::new(), Vec::new());
            second.package = "Beta Vendor".to_string();

            if reversed {
                index.add_entries(&[second, first]);
            } else {
                index.add_entries(&[first, second]);
            }

            let composed = get_composed(&index, ObjectKind::Table, "Customer").unwrap();
            assert_eq!(
                composed.base.package, "Alpha Vendor",
                "base choice must not depend on load order (reversed={reversed})"
            );
        }
    }
}
