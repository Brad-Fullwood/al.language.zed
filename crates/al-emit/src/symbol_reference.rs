//! Serialize extracted AL objects into alc's `SymbolReference.json` shape.
//!
//! Produces a `serde_json::Value` matching what `alc` writes: object-type
//! groupings, `TypeDefinition` objects, generated method `Id`s (via the cracked
//! [`super::method_id()`]), property/attribute value normalisation, etc. Verified
//! by differential testing against the local `alc` (see the project's emit
//! example + the spike doc).

use al_syntax::IdentifierText;
use serde_json::{json, Map, Value};

use super::manifest::InternalsVisibleTo;
use super::method_id::{combine_hash, fnv1_hash, fnv1_hash_bytes, member_id, method_id, ParamSig};
use super::package::source_file_reference;
use super::project::dependency_pages::{DependencyPages, Page, PageIndex};
use super::symbol_extract::{
    is_move_keyword, unquote, ControlChange, EmitObject, PageControl, PageView, PermissionDecl,
    QueryColumn, QueryElement, ReportLayout, ViewChange,
};
use super::type_text::{TypeShape, TypeSubject};
use al_symbols::model::{
    AttributeSymbol, EnumValueSymbol, FieldSymbol, KeySymbol, MethodSymbol, ObjectKind,
    ParameterSymbol, PropertyValue, SymbolEntry, VariableSymbol,
};
use al_syntax::language_data::nav_type_kind_id;

/// Package-level metadata for the `SymbolReference.json` header/footer.
#[derive(Debug, Clone)]
pub struct SymbolRefMeta {
    pub runtime_version: String,
    pub app_id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
}

/// A resolvable object reference: its id, plus the defining module's app-id when
/// it lives in a *referenced* app (`None` for project-local objects). External
/// references emit a `Subtype.ModuleId`; project ones do not.
#[derive(Clone, Default)]
pub struct ObjectRef {
    pub id: i32,
    /// The name as its declaration spells it. Empty when unknown.
    pub name: String,
    pub namespace: String,
    pub module_id: Option<String>,
}

/// `(object kind, lowercase object name)` → its reference (id + optional defining
/// module). The kind is part of the key because a table and a page routinely
/// share a name.
pub type Resolver = std::collections::HashMap<(ObjectKind, String), ObjectRef>;

/// The object kind an AL type keyword (`Record`, `Codeunit`, `Page`, ...) refers to.
pub(crate) fn type_keyword_kind(keyword: &str) -> Option<ObjectKind> {
    Some(match keyword.to_ascii_lowercase().as_str() {
        "record" | "table" => ObjectKind::Table,
        "codeunit" => ObjectKind::Codeunit,
        "page" | "testpage" => ObjectKind::Page,
        "report" | "testrequestpage" => ObjectKind::Report,
        "xmlport" => ObjectKind::XmlPort,
        "query" => ObjectKind::Query,
        "enum" => ObjectKind::Enum,
        "interface" => ObjectKind::Interface,
        "controladdin" => ObjectKind::ControlAddIn,
        _ => return None,
    })
}

/// Look an object up by kind and (any-case) name.
pub(crate) fn lookup<'r>(
    resolver: &'r Resolver,
    kind: ObjectKind,
    name: &str,
) -> Option<&'r ObjectRef> {
    resolver.get(&(kind, name.to_lowercase()))
}

/// The resolver key of an object in a namespace: `sales.tools.finder`.
pub(crate) fn qualified_key(namespace: &str, name: &str) -> Option<String> {
    let namespace = namespace.trim();
    (!namespace.is_empty()).then(|| format!("{namespace}.{name}").to_lowercase())
}

/// The resolver key of an object's id, for a reference such as `Record 18`.
pub(crate) fn id_key(id: i32) -> String {
    format!("id:{id}")
}

/// Look up the object a type names. A namespace qualified name resolves by its
/// full name, so a project object does not shadow a dependency object of the
/// same name in another namespace. An unqualified one resolves by name, where
/// project objects shadow dependency objects, as alc resolves the file's own
/// namespace first.
pub(crate) fn lookup_subject<'r>(
    resolver: &'r Resolver,
    shape: &TypeShape,
) -> Option<&'r ObjectRef> {
    let kind = type_keyword_kind(shape.keyword())?;
    match shape.subject.as_ref()? {
        TypeSubject::Id(id) => lookup(resolver, kind, &id_key(*id)),
        TypeSubject::Name(parts) => (parts.len() > 1)
            .then(|| lookup(resolver, kind, &parts.join(".")))
            .flatten()
            .or_else(|| lookup(resolver, kind, parts.last()?)),
    }
}

/// Symbols loaded from *referenced* apps (`.alpackages`), used to resolve
/// cross-app object ids and the field types of fields added to base
/// pages/reports. All keys are lowercased.
#[derive(Default, Clone)]
pub struct ExternalSymbols {
    /// (kind, object name) → id + defining module.
    pub resolver: Resolver,
    /// (table name, field name) → field type.
    pub field_types: std::collections::HashMap<(String, String), String>,
    /// (table name, field name) → field number.
    pub field_ids: std::collections::HashMap<(String, String), i32>,
    /// Dataset anchors of unambiguous dependency reports.
    pub(crate) report_dataitems: BaseDataItems,
    pub(crate) dependency_pages: DependencyPages,
    pub(crate) enum_interfaces: DependencyEnumInterfaces,
    /// Page name → its SourceTable name.
    pub page_source_tables: std::collections::HashMap<String, String>,
    /// `(kind, lowercase object name)` for binding checks that must distinguish
    /// e.g. a table from a page with the same name.
    pub object_kinds: std::collections::HashSet<(ObjectKind, String)>,
    /// Lowercase, brace-free app IDs of every successfully loaded dependency
    /// package. Used to reject an explicitly declared dependency that is absent
    /// from `.alpackages` instead of emitting against an incomplete symbol set.
    pub package_ids: std::collections::HashSet<String>,
    /// Lowercase, brace-free app ID → the highest version loaded for it, as the
    /// package states it. Compare with `version_key`.
    pub package_versions: std::collections::HashMap<String, String>,
    /// `(table, procedure)` for every procedure a dependency's table, or a
    /// dependency's extension of a table, declares. Lowercase.
    pub table_methods: std::collections::HashSet<(String, String)>,
}

/// The four `u32` parts of an app version such as `1.2.3.4`. A missing part
/// counts as 0. `None` when a part is not a number or there are more than four.
pub(crate) fn version_key(version: &str) -> Option<[u32; 4]> {
    let mut parts = [0u32; 4];
    for (count, text) in version.trim().split('.').enumerate() {
        if count == 4 {
            return None;
        }
        parts[count] = text.parse().ok()?;
    }
    Some(parts)
}

const OBJECT_GROUPS: &[(&str, Option<ObjectKind>, bool)] = &[
    ("Tables", Some(ObjectKind::Table), false),
    ("Codeunits", Some(ObjectKind::Codeunit), true),
    ("Pages", Some(ObjectKind::Page), false),
    ("PageExtensions", Some(ObjectKind::PageExtension), false),
    (
        "PageCustomizations",
        Some(ObjectKind::PageCustomization),
        false,
    ),
    ("TableExtensions", Some(ObjectKind::TableExtension), false),
    ("Reports", Some(ObjectKind::Report), true),
    ("XmlPorts", Some(ObjectKind::XmlPort), true),
    ("Queries", Some(ObjectKind::Query), true),
    ("Profiles", Some(ObjectKind::Profile), false),
    (
        "ProfileExtensions",
        Some(ObjectKind::ProfileExtension),
        false,
    ),
    ("ControlAddIns", Some(ObjectKind::ControlAddIn), true),
    ("EnumTypes", Some(ObjectKind::Enum), true),
    ("EnumExtensionTypes", Some(ObjectKind::EnumExtension), false),
    ("DotNetPackages", None, true),
    ("Interfaces", Some(ObjectKind::Interface), true),
    ("PermissionSets", Some(ObjectKind::PermissionSet), true),
    (
        "PermissionSetExtensions",
        Some(ObjectKind::PermissionSetExtension),
        true,
    ),
    ("ReportExtensions", Some(ObjectKind::ReportExtension), true),
];

#[derive(Default)]
struct NamespaceNode<'a> {
    objects: Vec<&'a EmitObject>,
    children: std::collections::BTreeMap<String, NamespaceNode<'a>>,
}

fn namespace_tree(objects: &[EmitObject]) -> NamespaceNode<'_> {
    let mut root = NamespaceNode::default();
    for object in objects {
        let mut node = &mut root;
        for segment in object
            .entry
            .namespace
            .split('.')
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
        {
            node = node.children.entry(segment.to_string()).or_default();
        }
        node.objects.push(object);
    }
    root
}

/// Build the project resolver merged over `external` (referenced-app objects);
/// project objects shadow referenced ones of the same kind and name.
pub(crate) fn merged_resolver(objects: &[EmitObject], external: &Resolver) -> Resolver {
    let mut resolver = external.clone();
    for o in objects {
        let local = ObjectRef {
            id: o.entry.id,
            name: o.entry.name.clone(),
            namespace: o.entry.namespace.clone(),
            module_id: None,
        };
        if o.entry.id != 0 {
            resolver.insert((o.entry.kind, id_key(o.entry.id)), local.clone());
        }
        if let Some(key) = qualified_key(&o.entry.namespace, &o.entry.name) {
            resolver.insert((o.entry.kind, key), local.clone());
        }
        resolver.insert((o.entry.kind, o.entry.name.to_lowercase()), local);
    }
    resolver
}

/// Build the full `SymbolReference.json` document. `external` resolves object
/// references (and base table field types / page source tables) that live in
/// referenced apps (System/Base) to their id + module. The document lists no
/// `InternalsVisibleToModules`. Use `build_symbol_reference_with_internals` for that.
pub fn build_symbol_reference(
    objects: &[EmitObject],
    meta: &SymbolRefMeta,
    external: &ExternalSymbols,
) -> Value {
    build_symbol_reference_with_internals(objects, meta, external, &[])
}

/// `build_symbol_reference` with the app's `internalsVisibleTo` list, written as
/// `InternalsVisibleToModules` in the same order.
pub fn build_symbol_reference_with_internals(
    objects: &[EmitObject],
    meta: &SymbolRefMeta,
    external: &ExternalSymbols,
    internals_visible_to: &[InternalsVisibleTo],
) -> Value {
    build_project_symbols(objects, meta, external, internals_visible_to, &[])
}

pub(crate) fn build_project_symbols(
    objects: &[EmitObject],
    meta: &SymbolRefMeta,
    external: &ExternalSymbols,
    internals_visible_to: &[InternalsVisibleTo],
    dependencies: &[al_types::app_json::Dependency],
) -> Value {
    let resolver = merged_resolver(objects, &external.resolver);
    let dependency_pages = external
        .dependency_pages
        .load(objects, &resolver, dependencies);

    // (table name, field name) → field type, for resolving page-field
    // SourceExpression types. Seeded from referenced apps; project tables override.
    let mut field_types = external.field_types.clone();
    let mut field_ids = external.field_ids.clone();
    let mut pages = std::collections::HashMap::new();
    // page name → its SourceTable, so page extensions can resolve added-field
    // types. Seeded from referenced apps; project pages override.
    let mut page_source_tables = external.page_source_tables.clone();
    // (report name, dataitem name) → where the base report has it, for the
    // columns and dataitems a report extension adds.
    let mut report_dataitems = BaseDataItems::new();
    // enum name → the interfaces it implements, for the values of an extension.
    let mut enum_interfaces = std::collections::HashMap::new();
    for o in objects {
        if matches!(o.entry.kind, ObjectKind::Table | ObjectKind::TableExtension) {
            let table_name = if o.entry.kind == ObjectKind::TableExtension {
                o.entry.extends.as_deref().unwrap_or(&o.entry.name)
            } else {
                &o.entry.name
            };
            for f in &o.entry.fields {
                field_types.insert(
                    (table_name.to_lowercase(), f.name.to_lowercase()),
                    field_type_text(f),
                );
                field_ids.insert((table_name.to_lowercase(), f.name.to_lowercase()), f.id);
            }
        }
        if o.entry.kind == ObjectKind::Page {
            pages.insert(o.entry.id, o);
            if let Some(st) = o
                .entry
                .properties
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case("SourceTable"))
            {
                page_source_tables.insert(
                    o.entry.name.to_lowercase(),
                    st.value.unquote_identifier().into_owned(),
                );
            }
        }
        if o.entry.kind == ObjectKind::Report {
            collect_base_dataitems(
                &o.query_elements,
                &o.entry.name.to_lowercase(),
                None,
                0,
                &mut report_dataitems,
            );
        }
        if o.entry.kind == ObjectKind::Enum {
            enum_interfaces.insert(o.entry.name.to_lowercase(), o.entry.implements.clone());
        }
    }

    let mut root = Map::new();
    root.insert("RuntimeVersion".into(), json!(meta.runtime_version));

    let ctx = SymbolRefCtx {
        resolver: &resolver,
        meta,
        field_types: &field_types,
        field_ids: &field_ids,
        pages: &pages,
        dependency_pages: &dependency_pages,
        page_source_tables: &page_source_tables,
        report_dataitems: &report_dataitems,
        dependency_dataitems: &external.report_dataitems,
        enum_interfaces: &enum_interfaces,
        dependency_interfaces: &external.enum_interfaces,
    };

    let namespaces = namespace_tree(objects);
    insert_namespaces(&mut root, &namespaces, &ctx);
    insert_object_groups(&mut root, &namespaces.objects, &ctx);

    let internals: Vec<Value> = internals_visible_to
        .iter()
        .map(|m| json!({"AppId": m.id, "Name": m.name, "Publisher": m.publisher}))
        .collect();
    root.insert("InternalsVisibleToModules".into(), Value::Array(internals));
    root.insert("AppId".into(), json!(meta.app_id));
    root.insert("Name".into(), json!(meta.name));
    root.insert("Publisher".into(), json!(meta.publisher));
    root.insert("Version".into(), json!(meta.version));
    Value::Object(root)
}

fn insert_object_groups(
    target: &mut Map<String, Value>,
    objects: &[&EmitObject],
    ctx: &SymbolRefCtx<'_>,
) {
    // `always` groups are present at every namespace level in alc output.
    // DotNetPackages has no source kind and therefore stays an empty array.
    for (key, kind, always) in OBJECT_GROUPS {
        let values: Vec<Value> = match kind {
            Some(kind) => objects
                .iter()
                .filter(|object| object.entry.kind == *kind)
                .map(|object| object_json(object, &ctx.meta.app_id, &ctx.meta.name, ctx))
                .collect(),
            None => Vec::new(),
        };
        if !values.is_empty() || *always {
            target.insert((*key).to_string(), Value::Array(values));
        }
    }
}

fn insert_namespaces(
    target: &mut Map<String, Value>,
    parent: &NamespaceNode<'_>,
    ctx: &SymbolRefCtx<'_>,
) {
    if parent.children.is_empty() {
        return;
    }
    let children = parent
        .children
        .iter()
        .map(|(name, child)| {
            let mut value = Map::new();
            insert_namespaces(&mut value, child, ctx);
            insert_object_groups(&mut value, &child.objects, ctx);
            value.insert("Name".into(), json!(name));
            Value::Object(value)
        })
        .collect();
    target.insert("Namespaces".into(), Value::Array(children));
}

/// alc's `ProfileSymbolReferences/<name>.json` files, read from the finished
/// symbol file: one per profile, then one per profile extension. Each holds the
/// object and the page customizations it names. alc looks only at objects
/// without a namespace.
pub fn build_profile_symbol_references(symbol_reference: &Value) -> Vec<(String, Vec<u8>)> {
    let group = |key: &str| symbol_reference[key].as_array();
    let mut out = Vec::new();
    for key in ["Profiles", "ProfileExtensions"] {
        for object in group(key).into_iter().flatten() {
            let customizations: Vec<String> = object["Properties"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|property| property["Name"] == "Customizations")
                .filter_map(|property| property["Value"].as_str())
                .flat_map(|names| split_unquoted(names, ','))
                .map(|name| name.trim().unquote_identifier().to_lowercase())
                .collect();
            let named = |page: &&Value| {
                let name = page["Name"].as_str().unwrap_or_default().to_lowercase();
                customizations.contains(&name)
            };
            let mut doc = Map::new();
            if let Some(pages) = group("PageCustomizations") {
                let pages: Vec<&Value> = pages.iter().filter(named).collect();
                doc.insert("PageCustomizations".into(), json!(pages));
            }
            doc.insert(key.into(), json!([object]));
            let name = metadata_name(object["Name"].as_str().unwrap_or_default());
            out.push((
                format!("ProfileSymbolReferences/{name}.json"),
                format!("\u{feff}{}", Value::Object(doc)).into_bytes(),
            ));
        }
    }
    out
}

type FieldTypes = std::collections::HashMap<(String, String), String>;

/// A dataitem of a base report: its table, the dataitem around it and how many
/// dataitems enclose it.
#[derive(Clone)]
pub(crate) struct BaseDataItem {
    pub(crate) table: String,
    pub(crate) owner: Option<String>,
    pub(crate) depth: usize,
}

pub(crate) type BaseDataItems = std::collections::HashMap<(String, String), BaseDataItem>;

/// The lookups every symbol-reference emitter needs, threaded as one reference.
struct SymbolRefCtx<'a> {
    resolver: &'a Resolver,
    meta: &'a SymbolRefMeta,
    field_types: &'a FieldTypes,
    field_ids: &'a std::collections::HashMap<(String, String), i32>,
    dependency_pages: &'a PageIndex,
    pages: &'a std::collections::HashMap<i32, &'a EmitObject>,
    page_source_tables: &'a std::collections::HashMap<String, String>,
    report_dataitems: &'a BaseDataItems,
    dependency_dataitems: &'a BaseDataItems,
    enum_interfaces: &'a std::collections::HashMap<String, Vec<String>>,
    dependency_interfaces: &'a DependencyEnumInterfaces,
}

/// The auto-generated strong-name `PublicKeyToken` alc assigns to an inline
/// control add-in: the first 8 bytes of `SHA256(UTF8(app/module name))`, lowercase
/// hex. Reverse-engineered from `SourceControlAddInTypeSymbol.CalculatePublicKeyToken`
/// — note it keys on the *app name*, so every add-in in an app shares one token.
pub(super) fn control_addin_public_key_token(app_name: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(app_name.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// alc's `MetadataName` for a control add-in: non-identifier characters → `_`.
pub(super) fn metadata_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn page_source_table(page: &EmitObject) -> String {
    page.entry
        .properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("SourceTable"))
        .map(|p| p.value.unquote_identifier().into_owned())
        .unwrap_or_default()
}

fn local_types(e: &SymbolEntry) -> LocalTypes {
    e.variables
        .iter()
        .map(|v| (v.name.to_lowercase(), v.type_name.clone()))
        .collect()
}

fn object_json(obj: &EmitObject, app_id: &str, app_name: &str, ctx: &SymbolRefCtx<'_>) -> Value {
    let SymbolRefCtx {
        resolver,
        field_types,
        page_source_tables,
        report_dataitems,
        ..
    } = ctx;
    let e = &obj.entry;
    let mut m = Map::new();

    // Extension objects record the base object they extend. Report extensions
    // name it `Target`, without its app; every other extension uses
    // `TargetObject`, where a base object in a *referenced* app is qualified
    // `#<moduleid-no-dashes>#<name>`.
    if let Some(target) = &e.extends {
        let key = if e.kind == ObjectKind::ReportExtension {
            "Target"
        } else {
            "TargetObject"
        };
        // Extensions name an object of their base kind (a table extension a table).
        let target_kind = e.kind.base_kind().unwrap_or(e.kind);
        let value = match target_kind {
            ObjectKind::Report => target.clone(),
            _ => qualified_object_name(target, target_kind, resolver),
        };
        m.insert(key.into(), json!(value));
    }

    let locals = local_types(e);

    // alc records an object's globals under `Variables` whatever the object
    // kind, ahead of the kind's own sections: a report writes
    // `Variables, RequestPage, …` and a report extension
    // `Target, Variables, …`. The key is absent when there are none.
    if !e.variables.is_empty() {
        m.insert("Variables".into(), variables_json(&e.variables, resolver));
    }

    let methods = methods_json(&e.methods, &obj.internal_methods, e, resolver);
    let is_page = matches!(
        e.kind,
        ObjectKind::Page | ObjectKind::PageExtension | ObjectKind::PageCustomization
    );
    if is_page && !methods.is_empty() {
        m.insert("Methods".into(), Value::Array(methods.clone()));
    }

    let add_in_token = control_addin_public_key_token(app_name);
    let base_page = e
        .extends
        .as_deref()
        .and_then(|page| lookup(resolver, ObjectKind::Page, &page.unquote_identifier()));
    let base_controls = ControlCtx {
        object_id: e.id,
        // An extension's `actionref` names an action of its own or of the base page.
        base_object_id: base_page.map_or(e.id, |page| page.id),
        own_actions: &declared_actions(obj),
        add_in_token: &add_in_token,
        source_table: "",
        field_types,
        resolver,
        locals: &locals,
        inject_editable_false: false,
    };

    if e.kind == ObjectKind::Page {
        let source_table = page_source_table(obj);
        insert_controls(
            &mut m,
            obj,
            &ControlCtx {
                source_table: &source_table,
                ..base_controls
            },
        );
    }

    let dependency_page = base_page
        .filter(|p| e.kind == ObjectKind::PageExtension && p.module_id.is_some())
        .and_then(|_| {
            ctx.dependency_pages
                .get(&e.extends.as_ref()?.unquote_identifier().to_lowercase())
        });
    let page = base_page
        .filter(|p| e.kind == ObjectKind::PageExtension && p.module_id.is_none())
        .and_then(|p| ctx.pages.get(&p.id).copied());

    // Page extensions and page customizations record layout change operations
    // against the base page, resolving added-field types through its SourceTable.
    if matches!(
        e.kind,
        ObjectKind::PageExtension | ObjectKind::PageCustomization
    ) && !obj.control_changes.is_empty()
    {
        let base_table = e
            .extends
            .as_deref()
            .and_then(|t| page_source_tables.get(&t.unquote_identifier().to_lowercase()))
            .cloned()
            .unwrap_or_default();
        let page_table = page.map(page_source_table).unwrap_or_default();
        let page_locals = page.map(|p| local_types(&p.entry)).unwrap_or_default();
        let page_actions = page.map(declared_actions).unwrap_or_default();
        let layout = page.map(|p| BaseLayout {
            controls: &p.page_controls,
            ctx: ControlCtx {
                object_id: p.entry.id,
                source_table: &page_table,
                locals: &page_locals,
                own_actions: &page_actions,
                ..base_controls
            },
        });
        let ctx = ControlCtx {
            source_table: &base_table,
            // alc forces every field added by a page customization non-editable in
            // the published symbol surface. This remains true for runtime 17.0.
            inject_editable_false: e.kind == ObjectKind::PageCustomization,
            ..base_controls
        };
        m.insert(
            "ControlChanges".into(),
            Value::Array(
                obj.control_changes
                    .iter()
                    .map(|change| {
                        layout_change_json(change, &ctx, layout.as_ref(), dependency_page)
                    })
                    .collect(),
            ),
        );
    }

    // alc 18.1 omits action moves, even in a mixed block. Other changes
    // still name their anchors as declared in the original action tree.
    let base_actions = page.map_or(&[][..], |p| p.page_actions.as_slice());
    let action_changes: Vec<Value> = obj
        .action_changes
        .iter()
        .filter(|change| !is_move_keyword(&change.kind))
        .map(|change| action_change_json(change, &base_controls, base_actions, dependency_page))
        .collect();
    if !action_changes.is_empty() {
        m.insert("ActionChanges".into(), Value::Array(action_changes));
    }
    if !obj.views.is_empty() {
        m.insert("Views".into(), views_json(&obj.views, &base_controls));
    }
    if !obj.view_changes.is_empty() {
        m.insert(
            "ViewChanges".into(),
            Value::Array(
                obj.view_changes
                    .iter()
                    .map(|change| view_change_json(change, &base_controls))
                    .collect(),
            ),
        );
    }

    if e.kind == ObjectKind::Report {
        // alc always emits a report's request page (an empty one when the report
        // declares no `requestpage`); `Controls` appears only when non-empty.
        let mut request_page = Map::new();
        let page = &obj.request_page;
        let page_locals: LocalTypes = e
            .variables
            .iter()
            .chain(&page.variables)
            .map(|v| (v.name.to_lowercase(), v.type_name.clone()))
            .collect();
        insert_controls(
            &mut request_page,
            obj,
            &ControlCtx {
                locals: &page_locals,
                ..base_controls
            },
        );
        if !page.variables.is_empty() {
            request_page.insert(
                "Variables".into(),
                variables_json(&page.variables, resolver),
            );
        }
        let methods = methods_json(&page.methods, &page.internal_methods, e, resolver);
        if !methods.is_empty() {
            request_page.insert("Methods".into(), Value::Array(methods));
        }
        insert_properties(&mut request_page, &page.properties, property_json);
        request_page.insert("Id".into(), json!(0));
        request_page.insert("Name".into(), json!("RequestOptionsPage"));
        m.insert("RequestPage".into(), Value::Object(request_page));
        m.insert(
            "DataItems".into(),
            Value::Array(
                obj.query_elements
                    .iter()
                    .map(|el| {
                        report_dataitem_json(el, "Report", e.id, None, 0, field_types, resolver)
                    })
                    .collect(),
            ),
        );
        m.insert("Labels".into(), report_labels_json(&obj.report_labels));
        m.insert("Layouts".into(), report_layouts_json(&obj.report_layouts));
    }

    if e.kind == ObjectKind::ReportExtension {
        // alc always writes a RequestPageExtension marker for a report
        // extension. Layout changes add its controls and source provenance.
        if obj.control_changes.is_empty() {
            m.insert(
                "RequestPage".into(),
                json!({ "Name": "RequestPageExtension" }),
            );
        } else {
            let control_changes: Vec<Value> = obj
                .control_changes
                .iter()
                .map(|change| control_change_json(change, &base_controls))
                .collect();
            m.insert(
                "RequestPage".into(),
                json!({
                    "ControlChanges": control_changes,
                    "ReferenceSourceFileName": source_file_reference(&obj.source_file),
                    "Name": "RequestPageExtension",
                }),
            );
        }
        // Added dataitems (recursive) and the flattened added columns, resolved
        // against the base report's dataitem tables.
        let base_report = e.extends.as_deref().unwrap_or("").to_lowercase();
        let external_report = lookup(resolver, ObjectKind::Report, &base_report)
            .is_some_and(|reference| reference.module_id.is_some());
        let report_dataitems = if external_report {
            ctx.dependency_dataitems
        } else {
            *report_dataitems
        };
        let dataitems: Vec<Value> = obj
            .dataset_changes
            .iter()
            .flat_map(|dc| {
                let anchor = report_dataitems.get(&(base_report.clone(), dc.anchor.to_lowercase()));

                // `addafter` and `addbefore` put the dataitem next to the anchor.
                let (owner, depth) = match anchor {
                    Some(item) if matches!(dc.kind.as_str(), "addbefore" | "addafter") => {
                        (item.owner.as_deref(), item.depth)
                    }
                    Some(item) => (Some(dc.anchor.as_str()), item.depth + 1),
                    None => (None, 0),
                };
                dc.dataitems.iter().map(move |item| (item, owner, depth))
            })
            .map(|(el, owner, depth)| {
                report_dataitem_json(
                    el,
                    "ReportExtension",
                    e.id,
                    owner,
                    depth,
                    field_types,
                    resolver,
                )
            })
            .collect();
        m.insert("DataItems".into(), Value::Array(dataitems));
        let mut columns: Vec<Value> = Vec::new();
        for dc in &obj.dataset_changes {
            let table = report_dataitems
                .get(&(base_report.clone(), dc.anchor.to_lowercase()))
                // A local table can shadow the dependency in the merged field map.
                .filter(|item| {
                    !external_report
                        || lookup(resolver, ObjectKind::Table, &item.table)
                            .is_some_and(|table| table.module_id.is_some())
                })
                .map(|item| item.table.to_lowercase())
                .unwrap_or_default();
            for QueryColumn { name, source, .. } in &dc.columns {
                let ty = column_type(source.as_deref(), &table, field_types);
                columns.push(json!({
                    "OwningDataItemName": dc.anchor,
                    "TypeDefinition": type_def_json(&ty, resolver),
                    "Id": member_id(name),
                    "Name": name,
                }));
            }
        }
        m.insert("Columns".into(), Value::Array(columns));
        m.insert("Labels".into(), report_labels_json(&obj.report_labels));
        m.insert("Layouts".into(), report_layouts_json(&obj.report_layouts));
    }
    if matches!(e.kind, ObjectKind::Enum | ObjectKind::EnumExtension) {
        let interfaces = implemented_interfaces(e, ctx);
        let values: Vec<Value> = e
            .enum_values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let props = obj
                    .enum_value_properties
                    .get(i)
                    .map(|p| p.as_slice())
                    .unwrap_or(&[]);
                enum_value_json(v, props, interfaces, resolver)
            })
            .collect();
        m.insert("Values".into(), Value::Array(values));
    }
    if !e.implements.is_empty() {
        m.insert("ImplementedInterfaces".into(), json!(e.implements));
    }
    if !e.fields.is_empty() {
        m.insert(
            "Fields".into(),
            Value::Array(e.fields.iter().map(|f| field_json(f, resolver)).collect()),
        );
    }
    if !e.keys.is_empty() {
        m.insert(
            "Keys".into(),
            Value::Array(e.keys.iter().map(key_json).collect()),
        );
    }
    if !obj.field_groups.is_empty() {
        m.insert(
            "FieldGroups".into(),
            Value::Array(obj.field_groups.iter().map(key_json).collect()),
        );
    }
    if e.kind == ObjectKind::Query {
        m.insert(
            "Elements".into(),
            Value::Array(
                obj.query_elements
                    .iter()
                    .map(|el| query_element_json(el, resolver))
                    .collect(),
            ),
        );
    }
    if matches!(
        e.kind,
        ObjectKind::PermissionSet | ObjectKind::PermissionSetExtension
    ) {
        m.insert(
            "Permissions".into(),
            Value::Array(
                obj.permissions
                    .iter()
                    .map(|p| permission_json(p, resolver))
                    .collect(),
            ),
        );
    }
    if !is_page && !methods.is_empty() && e.kind != ObjectKind::ControlAddIn {
        m.insert("Methods".into(), Value::Array(methods.clone()));
    }
    // ControlAddIns carry an assembly identity instead of object members. An
    // explicit `PublicKeyToken` property (external add-ins) is used as-is;
    // otherwise alc derives the inline add-in's strong-name token from the app
    // name (`SHA256(app name)[..8]`, shared by every add-in in the app).
    if e.kind == ObjectKind::ControlAddIn {
        let token = e
            .properties
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case("PublicKeyToken"))
            .map(|p| p.value.clone())
            .unwrap_or_else(|| control_addin_public_key_token(app_name));
        m.insert("PublicKeyToken".into(), json!(token));
        let metadata_name = metadata_name(&e.name);
        // alc only writes this redundant field when sanitising the AL name
        // changes it (for example, `My Addin` → `My_Addin`).
        if metadata_name != e.name {
            m.insert("MetadataName".into(), json!(metadata_name));
        }
        if !methods.is_empty() {
            m.insert("Methods".into(), Value::Array(methods.clone()));
        }
        // alc writes the name and parameters of an event.
        let events: Vec<Value> = obj
            .add_in_events
            .iter()
            .map(|event| {
                let mut m = Map::new();
                insert_parameters(&mut m, event, resolver);
                m.insert("Name".into(), json!(event.name));
                Value::Object(m)
            })
            .collect();
        if !events.is_empty() {
            m.insert("Events".into(), Value::Array(events));
        }
    }
    m.insert(
        "ReferenceSourceFileName".into(),
        json!(source_file_reference(&obj.source_file)),
    );
    if e.kind == ObjectKind::Page && has_action_refs(obj) {
        m.insert("HasActionsV2".into(), json!(true));
    }
    if !e.properties.is_empty() && e.kind != ObjectKind::ControlAddIn {
        m.insert(
            "Properties".into(),
            Value::Array(
                e.properties
                    .iter()
                    .map(|p| object_property_json(p, e, ctx))
                    .collect(),
            ),
        );
    }
    // Profiles and control add-ins have no numeric object id.
    if !matches!(
        e.kind,
        ObjectKind::Profile | ObjectKind::ProfileExtension | ObjectKind::ControlAddIn
    ) {
        m.insert("Id".into(), json!(object_id(e, app_id, ctx)));
    }
    m.insert("Name".into(), json!(e.name));
    Value::Object(m)
}

/// The procedures another object can use. A local procedure is left out unless
/// it publishes an event, which subscribers name.
fn methods_json(
    methods: &[MethodSymbol],
    internal: &[bool],
    owner: &SymbolEntry,
    resolver: &Resolver,
) -> Vec<Value> {
    methods
        .iter()
        .enumerate()
        .filter(|(_, mth)| !mth.is_local || is_event_publisher(mth))
        .map(|(index, mth)| {
            let is_internal = mth.is_internal || internal.get(index) == Some(&true);
            method_json(mth, owner.id, is_internal, owner.kind, resolver)
        })
        .collect()
}

/// Every action of an object, with the actions its extension changes add.
fn action_nodes(obj: &EmitObject) -> Vec<&PageControl> {
    let mut pending: Vec<&PageControl> = obj
        .page_actions
        .iter()
        .chain(
            obj.action_changes
                .iter()
                .flat_map(|change| &change.controls),
        )
        .collect();
    let mut nodes = Vec::new();
    while let Some(node) = pending.pop() {
        pending.extend(&node.children);
        nodes.push(node);
    }
    nodes
}

fn declared_actions(obj: &EmitObject) -> std::collections::HashSet<String> {
    action_nodes(obj)
        .iter()
        .map(|node| node.name.to_lowercase())
        .collect()
}

fn has_action_refs(obj: &EmitObject) -> bool {
    action_nodes(obj)
        .iter()
        .any(|node| node.keyword == "actionref")
}

/// Split on `separator` outside quoted names.
fn split_unquoted(text: &str, separator: char) -> Vec<&str> {
    let mut quoted = false;
    text.split(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == separator && !quoted
    })
    .collect()
}

/// The resolver keeps the first matching dependency. For positional enum
/// slots we must also know whether another declaration made that name ambiguous.
#[derive(Clone, Default)]
pub(crate) struct DependencyEnumInterfaces {
    by_name: std::collections::HashMap<String, Option<EnumDeclaration>>,
}

#[derive(Clone, PartialEq)]
struct EnumDeclaration {
    module: String,
    id: i32,
    interfaces: Vec<String>,
}

impl DependencyEnumInterfaces {
    pub(crate) fn record(&mut self, module: &str, entry: &SymbolEntry) {
        let declaration = EnumDeclaration {
            module: module.to_owned(),
            id: entry.id,
            interfaces: entry.implements.clone(),
        };
        for key in std::iter::once(entry.name.to_lowercase())
            .chain(qualified_key(&entry.namespace, &entry.name))
        {
            self.by_name
                .entry(key)
                .and_modify(|existing| {
                    if existing.as_ref() != Some(&declaration) {
                        *existing = None;
                    }
                })
                .or_insert_with(|| Some(declaration.clone()));
        }
    }

    fn resolve(&self, name: &str, target: &ObjectRef) -> Option<&[String]> {
        let declaration = self.by_name.get(name)?.as_ref()?;
        (target.module_id.as_ref()? == &declaration.module
            && target.id == declaration.id
            && !declaration.interfaces.is_empty())
        .then_some(declaration.interfaces.as_slice())
    }
}

/// A missing or ambiguous dependency order keeps the original assignment order.
fn implemented_interfaces<'a>(
    e: &'a SymbolEntry,
    ctx: &'a SymbolRefCtx<'_>,
) -> Option<&'a [String]> {
    let Some(base) = &e.extends else {
        return Some(&e.implements);
    };
    let name = base.unquote_identifier().to_lowercase();
    let target = lookup(ctx.resolver, ObjectKind::Enum, &name)?;
    if target.module_id.is_some() {
        ctx.dependency_interfaces.resolve(&name, target)
    } else {
        ctx.enum_interfaces.get(&name).map(Vec::as_slice)
    }
}

/// `IA = "Impl A", IB = "Impl B"` as alc writes it: the codeunit id for each
/// interface of the enum in declaration order, 0 for one that is not named.
fn implementation_ids(value: &str, interfaces: Option<&[String]>, resolver: &Resolver) -> String {
    let key = |name: &str| {
        split_unquoted(name, '.')
            .last()
            .map(|part| part.trim().unquote_identifier().to_lowercase())
            .unwrap_or_default()
    };
    let named: Vec<(String, i32)> = split_unquoted(value, ',')
        .iter()
        .filter_map(|pair| {
            let parts = split_unquoted(pair, '=');
            let [interface, codeunit] = parts.as_slice() else {
                return None;
            };
            let id = lookup(resolver, ObjectKind::Codeunit, &key(codeunit)).map_or(0, |c| c.id);
            Some((key(interface), id))
        })
        .collect();
    let ids: Vec<String> = match interfaces {
        Some(interfaces) => interfaces
            .iter()
            .map(|interface| {
                named
                    .iter()
                    .find(|(name, _)| *name == key(interface))
                    .map_or(0, |(_, id)| *id)
                    .to_string()
            })
            .collect(),
        None => named.iter().map(|(_, id)| id.to_string()).collect(),
    };
    ids.join(",")
}

/// Objects with a declared id use it. Interfaces have no declared id in AL, so
/// they get the generated id alc computes in `InterfaceObjectMembers`.
fn object_id(e: &SymbolEntry, app_id: &str, ctx: &SymbolRefCtx<'_>) -> i32 {
    if e.id != 0 {
        e.id
    } else if e.kind == ObjectKind::Interface {
        interface_object_id(e, app_id, ctx)
    } else {
        0
    }
}

/// Generated interface object id, a port of
/// `InterfaceObjectMembers.CalculateInterfaceId` (decompiled from
/// Microsoft.Dynamics.Nav.CodeAnalysis.dll 18.0.43.1464, same output on
/// 18.1.2842859 for the contract corpus):
///
/// 1. FNV of the upper-cased qualified display name (`Namespace.Name`, quoted
///    when the name is not a bare identifier),
/// 2. combined with FNV of the AppId GUID bytes (`Guid.ToByteArray()`),
/// 3. combined with each extended interface's id, sorted ascending,
/// 4. combined with each method's `MethodSymbol.Id`, sorted ascending,
/// 5. masked with `0x7FFFFFFF`.
///
/// Step 3 is not ported: `symbol_extract` does not record `interface X extends
/// Y` (the `extends` clause lands in `SymbolEntry::extends` and only keeps the
/// last name), so no interface here has an extended list yet. The quoted name,
/// namespace and method steps match alc in `emit_differential`.
fn interface_object_id(e: &SymbolEntry, app_id: &str, ctx: &SymbolRefCtx<'_>) -> i32 {
    let display = if needs_quoting(&e.name) {
        format!("\"{}\"", e.name)
    } else {
        e.name.clone()
    };
    let qualified = if e.namespace.trim().is_empty() {
        display
    } else {
        format!("{}.{display}", e.namespace.trim())
    };
    // Match .NET ToUpperInvariant's simple one-to-one mapping rather than
    // Rust's full case mapping, as method ID normalization does.
    let mut h = fnv1_hash(&crate::method_id::to_upper_invariant(&qualified));
    if let Some(bytes) = guid_to_bytes_le(app_id) {
        h = combine_hash(h, fnv1_hash_bytes(&bytes));
    }
    // Interface methods hash with object id 0, as `method_json` emits them.
    let mut methods: Vec<i32> = e
        .methods
        .iter()
        .filter(|mth| !mth.is_local)
        .map(|mth| method_id_for(mth, 0, ctx.resolver))
        .collect();
    methods.sort_unstable();
    for id in methods {
        h = combine_hash(h, id);
    }
    h & 0x7FFF_FFFF
}

/// AL quotes an identifier that isn't a bare identifier (contains a non
/// `[A-Za-z0-9_]` char, or starts with a digit). Matches alc's
/// `ToDisplayString` quoting for the interface-id hash.
fn needs_quoting(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_ascii_digit() => true,
        Some(c) if !(c.is_ascii_alphanumeric() || c == '_') => true,
        _ => name
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '_')),
    }
}

/// Parse a GUID string into .NET `Guid.ToByteArray()` byte order (first three
/// components little-endian, last eight as-written).
fn guid_to_bytes_le(guid: &str) -> Option<[u8; 16]> {
    let parts: Vec<&str> = guid.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let d1 = u32::from_str_radix(parts[0], 16).ok()?;
    let d2 = u16::from_str_radix(parts[1], 16).ok()?;
    let d3 = u16::from_str_radix(parts[2], 16).ok()?;
    let tail_hex = format!("{}{}", parts[3], parts[4]); // 16 hex chars → 8 bytes
    if tail_hex.len() != 16 {
        return None;
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&d1.to_le_bytes());
    out[4..6].copy_from_slice(&d2.to_le_bytes());
    out[6..8].copy_from_slice(&d3.to_le_bytes());
    for i in 0..8 {
        out[8 + i] = u8::from_str_radix(&tail_hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The method's effective return type: an explicit one, or the implicit
/// `Boolean` of a `[TryFunction]`.
pub(crate) fn effective_return_type(mth: &MethodSymbol) -> Option<String> {
    if let Some(rt) = &mth.return_type {
        return Some(rt.clone());
    }
    if mth
        .attributes
        .iter()
        .any(|a| a.name.eq_ignore_ascii_case("TryFunction"))
    {
        return Some("Boolean".to_string());
    }
    None
}

fn method_json(
    mth: &MethodSymbol,
    object_id: i32,
    is_internal: bool,
    kind: ObjectKind,
    resolver: &Resolver,
) -> Value {
    let mut m = Map::new();
    if is_internal {
        m.insert("IsInternal".into(), json!(true));
    }
    if mth.is_protected {
        m.insert("IsProtected".into(), json!(true));
    }
    if mth.is_local {
        m.insert("IsLocal".into(), json!(true));
    }
    if let Some(rt) = effective_return_type(mth) {
        m.insert("ReturnTypeDefinition".into(), type_def_json(&rt, resolver));
    }
    if matches!(kind, ObjectKind::Interface | ObjectKind::ControlAddIn) {
        // alc's kind for a method that is declared without a body.
        m.insert("MethodKind".into(), json!(5));
    }
    insert_parameters(&mut m, mth, resolver);
    if !mth.attributes.is_empty() {
        m.insert(
            "Attributes".into(),
            Value::Array(mth.attributes.iter().map(attribute_json).collect()),
        );
    }
    m.insert("Id".into(), json!(method_id_for(mth, object_id, resolver)));
    m.insert("Name".into(), json!(mth.name));
    Value::Object(m)
}

fn insert_parameters(m: &mut Map<String, Value>, mth: &MethodSymbol, resolver: &Resolver) {
    if !mth.parameters.is_empty() {
        m.insert(
            "Parameters".into(),
            Value::Array(
                mth.parameters
                    .iter()
                    .map(|p| param_json(p, resolver))
                    .collect(),
            ),
        );
    }
}

/// Whether a procedure publishes an event.
pub(crate) fn is_event_publisher(mth: &MethodSymbol) -> bool {
    mth.attributes.iter().any(|attribute| {
        ["IntegrationEvent", "BusinessEvent", "InternalEvent"]
            .iter()
            .any(|event| attribute.name.eq_ignore_ascii_case(event))
    })
}

pub(crate) fn method_id_for(mth: &MethodSymbol, object_id: i32, resolver: &Resolver) -> i32 {
    let return_kind = effective_return_type(mth)
        .as_deref()
        .map(|return_type| nav_kind(&TypeShape::parse(return_type)))
        .unwrap_or(0); // None = 0
    let disambiguate = method_requires_disambiguation(mth);
    let params: Vec<ParamSig> = mth
        .parameters
        .iter()
        .map(|p| {
            let shape = TypeShape::parse(&p.type_name);
            ParamSig {
                kind: param_kind_for_hash(&shape),
                is_var: p.is_var,
                subtype_hash: subtype_hash_for(&shape, resolver),
            }
        })
        .collect();
    method_id(
        &mth.name,
        return_kind,
        &params,
        disambiguate,
        object_id as i64,
    )
}

/// alc's `RequiresRuntimeOverloadDisambiguation`: the method is overloadable
/// (a normal procedure, not an event/subscriber) and has at least one parameter
/// whose type carries a subtype (Record/Enum/Codeunit/Page/Interface/…).
fn method_requires_disambiguation(mth: &MethodSymbol) -> bool {
    if is_event_or_subscriber(mth) {
        return false;
    }
    mth.parameters
        .iter()
        .map(|p| TypeShape::parse(&p.type_name))
        .any(|shape| shape.dimensions.is_empty() && is_subtype_kind(shape.keyword()))
}

fn is_event_or_subscriber(mth: &MethodSymbol) -> bool {
    mth.attributes.iter().any(|a| {
        matches!(
            a.name.to_ascii_lowercase().as_str(),
            "integrationevent"
                | "businessevent"
                | "internalevent"
                | "externalbusinessevent"
                | "eventsubscriber"
        )
    })
}

/// The kinds whose parameters carry a subtype (matching alc's
/// `IsParameterWithSubtype`).
fn is_subtype_kind(base: &str) -> bool {
    matches!(
        base.to_ascii_lowercase().as_str(),
        "record"
            | "table"
            | "codeunit"
            | "page"
            | "xmlport"
            | "query"
            | "enum"
            | "interface"
            | "dotnet"
            | "list"
            | "dictionary"
            | "testpage"
            | "testrequestpage"
    )
}

/// alc's `GetSubTypeHashCodeForNewVersions`: the referenced object's id for an
/// object type, the hash of the name for an interface, a hash over the arguments
/// for `List` and `Dictionary`, and 1 for every other parameter type.
fn subtype_hash_for(shape: &TypeShape, resolver: &Resolver) -> i32 {
    if !shape.dimensions.is_empty() {
        return 1;
    }
    subject_hash(shape, resolver).unwrap_or(1)
}

fn subject_hash(shape: &TypeShape, resolver: &Resolver) -> Option<i32> {
    match shape.keyword().to_ascii_lowercase().as_str() {
        "record" | "table" | "codeunit" | "page" | "xmlport" | "query" | "enum" | "testpage"
        | "testrequestpage" => Some(lookup_subject(resolver, shape).map_or(0, |found| found.id)),
        "interface" => Some(
            shape
                .subject
                .as_ref()
                .and_then(TypeSubject::object_name)
                .map_or(0, fnv1_hash),
        ),
        "list" | "dictionary" => Some(generic_hash(shape, resolver)),
        _ => None,
    }
}

/// The hash of a `List` or `Dictionary` type (alc from runtime 11.0): its kind,
/// the symbol kind of each argument (with the id for an enum), then each
/// argument's own hash.
fn generic_hash(shape: &TypeShape, resolver: &Resolver) -> i32 {
    const NAMED_TYPE: i32 = 2;
    const CODEUNIT: i32 = 11;
    const ENUM: i32 = 22;
    const INTERFACE: i32 = 25;

    let arguments = &shape.arguments;
    let mut hash = combine_hash(nav_kind(shape), arguments.len() as i32);
    for argument in arguments {
        let keyword = argument.keyword();
        if keyword.eq_ignore_ascii_case("Enum") {
            let id = lookup_subject(resolver, argument).map_or(0, |found| found.id);
            hash = combine_hash(combine_hash(hash, ENUM), id);
        } else if keyword.eq_ignore_ascii_case("Interface") {
            hash = combine_hash(hash, INTERFACE);
        } else if keyword.eq_ignore_ascii_case("Codeunit") {
            hash = combine_hash(hash, CODEUNIT);
        } else {
            hash = combine_hash(hash, NAMED_TYPE);
        }
    }
    for argument in arguments {
        let argument_hash = subject_hash(argument, resolver).unwrap_or_else(|| {
            let kind = nav_kind(argument);
            argument
                .length()
                .map_or(kind, |length| combine_hash(kind, length))
        });
        hash = combine_hash(hash, argument_hash);
    }
    hash
}

/// The `NavTypeKind` id of a type, from the generated `nav_type_kinds` data.
/// Unknown types have the id 0.
fn nav_kind(shape: &TypeShape) -> i32 {
    const ARRAY: i32 = 1;
    if !shape.dimensions.is_empty() {
        return ARRAY;
    }
    nav_type_kind_id(shape.keyword()).unwrap_or(0)
}

/// The parameter `NavTypeKind` id as it enters the method-id hash. alc clears the
/// `_ReturnValue` flag (`0x80000`) for the kinds that `ignore_return_value` lists.
fn param_kind_for_hash(shape: &TypeShape) -> i32 {
    let kind = nav_kind(shape);
    if shape.dimensions.is_empty() && ignore_return_value(shape.keyword()) {
        kind & !0x0008_0000
    } else {
        kind
    }
}

/// alc's `ReturnValuesAddedForRuntimeVersion7` set — the kinds whose param hash
/// clears the flag. Read from the compiler (not AL language data).
fn ignore_return_value(base: &str) -> bool {
    matches!(
        base.to_ascii_lowercase().as_str(),
        "table"
            | "testrequestpage"
            | "testpage"
            | "file"
            | "notification"
            | "recordref"
            | "fieldref"
            | "keyref"
            | "instream"
            | "outstream"
            | "variant"
            | "filterpagebuilder"
            | "sessionsettings"
            | "httpclient"
            | "httprequestmessage"
            | "httpresponsemessage"
            | "httpcontent"
            | "record"
            | "codeunit"
            | "page"
            | "report"
            | "xmlport"
            | "query"
            | "list"
            | "dictionary"
            | "interface"
            | "notificationscope"
            | "dateformula"
            | "recordid"
    )
}

fn param_json(p: &ParameterSymbol, resolver: &Resolver) -> Value {
    let mut m = Map::new();
    // alc orders a var parameter's `IsVar` flag before `Name`.
    if p.is_var {
        m.insert("IsVar".into(), json!(true));
    }
    m.insert("Name".into(), json!(p.name));
    m.insert(
        "TypeDefinition".into(),
        type_def_json(&p.type_name, resolver),
    );
    Value::Object(m)
}

/// Split an `OptionMembers` property value into its members, each unquoted
/// (`" ",Red` → `[" ", "Red"]`).
fn option_members(value: &str) -> Vec<String> {
    TypeShape::parse(&format!("Option {value}")).option_members
}

/// A field's type with the members of its `OptionMembers` property.
pub(crate) fn field_type_text(f: &FieldSymbol) -> String {
    let mut shape = TypeShape::parse(&f.type_name);
    if shape.name != "Option" {
        return f.type_name.clone();
    }
    if let Some(members) = f
        .properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("OptionMembers"))
    {
        shape.option_members = option_members(&members.value);
    }
    shape.to_text()
}

fn field_json(f: &FieldSymbol, resolver: &Resolver) -> Value {
    let mut m = Map::new();
    m.insert(
        "TypeDefinition".into(),
        type_def_json(&field_type_text(f), resolver),
    );
    if !f.properties.is_empty() {
        m.insert(
            "Properties".into(),
            Value::Array(f.properties.iter().map(property_json).collect()),
        );
    }
    m.insert("Id".into(), json!(f.id));
    m.insert("Name".into(), json!(f.name));
    Value::Object(m)
}

fn key_json(k: &KeySymbol) -> Value {
    let mut m = Map::new();
    m.insert("FieldNames".into(), json!(k.field_names));
    if !k.properties.is_empty() {
        m.insert(
            "Properties".into(),
            Value::Array(k.properties.iter().map(property_json).collect()),
        );
    }
    m.insert("Name".into(), json!(k.name));
    Value::Object(m)
}

/// `ControlKind` value for a page-control keyword (RE'd from alc's enum).
fn control_kind(keyword: &str) -> i32 {
    match keyword {
        "area" => 0,
        "group" => 1,
        "cuegroup" => 2,
        "repeater" => 3,
        "fixed" => 4,
        "grid" => 5,
        "part" => 6,
        "systempart" => 7,
        "field" => 8,
        "label" => 9,
        "usercontrol" => 10,
        "chartpart" => 11,
        _ => 0,
    }
}

/// `ActionKind` value for a page-action keyword.
fn action_kind(keyword: &str) -> i32 {
    match keyword {
        "area" => 0,
        "group" => 1,
        "action" => 2,
        "separator" => 3,
        "actionref" => 4,
        "customaction" => 5,
        "systemaction" => 6,
        "fileuploadaction" => 7,
        _ => 0,
    }
}

fn member_id_for(object_id: i32, name: &str) -> i32 {
    member_id(&format!("{object_id}{name}"))
}

type LocalTypes = std::collections::HashMap<String, String>;

/// What a page control needs beyond itself: its enclosing object, that
/// object's source table and the three type lookups, plus the page-extension
/// flag that forces `Editable = false` onto every emitted control.
#[derive(Clone, Copy)]
struct ControlCtx<'a> {
    object_id: i32,
    /// The extended page, or the object itself.
    base_object_id: i32,
    /// Lower case names of the actions the object declares.
    own_actions: &'a std::collections::HashSet<String>,
    /// The token of the control add-ins in this app.
    add_in_token: &'a str,
    source_table: &'a str,
    field_types: &'a FieldTypes,
    resolver: &'a Resolver,
    locals: &'a LocalTypes,
    inject_editable_false: bool,
}

/// Resolve a field's `SourceExpression` to a type: `Rec."No."` → the source
/// table's field type; a bare name → a local variable's type (report request
/// pages). Project-local resolution only.
fn resolve_field_type(
    source_expr: Option<&String>,
    source_table: &str,
    ft: &FieldTypes,
    locals: &LocalTypes,
) -> String {
    let Some(expr) = source_expr else {
        return "None".to_string();
    };
    if let Some(field) = expr.strip_prefix("Rec.") {
        let field = field.unquote_identifier();
        return ft
            .get(&(source_table.to_lowercase(), field.to_lowercase()))
            .cloned()
            .unwrap_or_else(|| "None".to_string());
    }
    locals
        .get(&expr.unquote_identifier().to_lowercase())
        .cloned()
        .unwrap_or_else(|| "None".to_string())
}

/// Control/action property value. alc encodes option-valued props
/// (e.g. `ApplicationArea`) with a leading `#`.
fn control_property_json(p: &PropertyValue) -> Value {
    let value = if p.name.eq_ignore_ascii_case("ApplicationArea") {
        format!("#{}", p.value)
    } else if EXPRESSION_PROPERTIES
        .iter()
        .any(|name| p.name.eq_ignore_ascii_case(name))
    {
        p.value.clone()
    } else {
        normalize_property_value(&p.value)
    };
    json!({ "Name": p.name, "Value": value })
}

/// Control and action properties that take a Boolean expression. alc writes the
/// expression as it stands in the source, a plain `false` included.
const EXPRESSION_PROPERTIES: &[&str] = &[
    "Editable",
    "Enabled",
    "HideValue",
    "QuickEntry",
    "ShowMandatory",
    "StyleExpr",
    "Visible",
];

/// alc's number of a system part.
fn system_part_kind(name: &str) -> Option<i32> {
    match name.to_ascii_lowercase().as_str() {
        "notes" => Some(1),
        "links" => Some(2),
        "mynotes" => Some(3),
        "outlook" => Some(4),
        _ => None,
    }
}

fn control_json(c: &PageControl, ctx: &ControlCtx<'_>) -> Value {
    let ControlCtx {
        object_id,
        add_in_token,
        source_table,
        field_types,
        resolver,
        locals,
        inject_editable_false,
        ..
    } = *ctx;
    let mut m = Map::new();
    let kind = control_kind(&c.keyword);
    if kind != 0 {
        m.insert("Kind".into(), json!(kind));
    }
    if !c.children.is_empty() {
        m.insert(
            "Controls".into(),
            Value::Array(c.children.iter().map(|ch| control_json(ch, ctx)).collect()),
        );
    }
    if !c.actions.is_empty() {
        m.insert("Actions".into(), actions_json(&c.actions, ctx));
    }
    if let (true, Some(page)) = (c.keyword == "part", &c.source_expr) {
        if let Some(page) = lookup_subject(resolver, &TypeShape::parse(&format!("Page {page}"))) {
            m.insert(
                "RelatedPagePartId".into(),
                json!({ "Name": "", "Id": page.id }),
            );
        }
    }
    if let (true, Some(add_in)) = (c.keyword == "usercontrol", &c.source_expr) {
        let name = unquote(add_in);
        m.insert(
            "RelatedControlAddIn".into(),
            json!(qualified_object_name(
                &name,
                ObjectKind::ControlAddIn,
                resolver
            )),
        );
        if lookup(resolver, ObjectKind::ControlAddIn, &name)
            .is_some_and(|add_in| add_in.module_id.is_none())
        {
            m.insert("RelatedControlAddInPublicKey".into(), json!(add_in_token));
        }
    }
    // Fields carry the resolved source type + a SourceExpression property;
    // containers get TypeDefinition None.
    if c.keyword == "field" {
        let ty = resolve_field_type(c.source_expr.as_ref(), source_table, field_types, locals);
        m.insert("TypeDefinition".into(), type_def_json(&ty, resolver));
    } else {
        m.insert("TypeDefinition".into(), json!({ "Name": "None" }));
    }
    let part = c.source_expr.as_deref().map(str::trim).unwrap_or_default();
    if c.keyword == "systempart" {
        if let Some(kind) = system_part_kind(&unquote(part)) {
            m.insert("SystemPartKind".into(), json!(kind));
        }
    }
    if c.keyword == "chartpart" {
        m.insert("ChartPartId".into(), json!(unquote(part)));
    }
    let mut props: Vec<Value> = c.properties.iter().map(control_property_json).collect();
    // Page customizations force added fields non-editable (runtime < 16.0) unless
    // the author set Editable explicitly. alc records it before SourceExpression.
    if inject_editable_false
        && c.keyword == "field"
        && !c
            .properties
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case("Editable"))
    {
        props.push(json!({ "Name": "Editable", "Value": "False" }));
    }
    if c.keyword == "field" {
        if let Some(expr) = &c.source_expr {
            props.push(json!({ "Name": "SourceExpression", "Value": expr }));
        }
    }
    for (keyword, property, part_type) in [
        ("systempart", "SystemPartId", "System"),
        ("chartpart", "ChartPartId", "Chart"),
    ] {
        if c.keyword == keyword {
            props.push(json!({ "Name": property, "Value": part }));
            props.push(json!({ "Name": "PartType", "Value": part_type }));
        }
    }
    if !props.is_empty() {
        m.insert("Properties".into(), Value::Array(props));
    }
    m.insert("Id".into(), json!(member_id_for(object_id, &c.name)));
    m.insert("Name".into(), json!(c.name));
    Value::Object(m)
}

/// `ChangeKind` value for a page/report-extension change keyword (RE'd from
/// alc's `ChangeKind` enum).
fn change_kind(keyword: &str) -> i32 {
    match keyword {
        "add" => 0,
        "addfirst" => 1,
        "addlast" => 2,
        "addbefore" => 3,
        "addafter" => 4,
        "movefirst" => 5,
        "movelast" => 6,
        "movebefore" => 7,
        "moveafter" => 8,
        "modify" => 9,
        _ => 0,
    }
}

struct BaseLayout<'a> {
    controls: &'a [PageControl],
    ctx: ControlCtx<'a>,
}

fn find_control<'a>(controls: &'a [PageControl], name: &str) -> Option<&'a PageControl> {
    controls.iter().find_map(|control| {
        if control.name.eq_ignore_ascii_case(name) {
            Some(control)
        } else {
            find_control(&control.children, name)
        }
    })
}

fn control_change_json(ch: &ControlChange, ctx: &ControlCtx<'_>) -> Value {
    layout_change_json(ch, ctx, None, None)
}

fn layout_change_json(
    ch: &ControlChange,
    ctx: &ControlCtx<'_>,
    layout: Option<&BaseLayout<'_>>,
    dependency: Option<&Page>,
) -> Value {
    let mut controls: Vec<Value> = ch.controls.iter().map(|c| control_json(c, ctx)).collect();
    let mut anchor = ch.anchor.as_str();
    if let Some(base) = layout {
        if let Some(control) = find_control(base.controls, anchor) {
            anchor = &control.name;
        }
        // A move publishes the original subtree with the base page's IDs and field types.
        for name in &ch.moved_names {
            if let Some(control) = find_control(base.controls, name) {
                controls.push(control_json(control, &base.ctx));
            }
        }
    } else if let Some(page) = dependency {
        anchor = page.control_name(anchor).unwrap_or(anchor);
        controls.extend(
            ch.moved_names
                .iter()
                .filter_map(|name| page.control(name).cloned()),
        );
    }
    let mut m = Map::new();
    m.insert("Anchor".into(), json!(anchor));
    m.insert("ChangeKind".into(), json!(change_kind(&ch.kind)));
    if !ch.properties.is_empty() {
        m.insert(
            "Properties".into(),
            Value::Array(ch.properties.iter().map(control_property_json).collect()),
        );
    }
    if !controls.is_empty() {
        m.insert("Controls".into(), Value::Array(controls));
    }
    Value::Object(m)
}

fn action_change_json(
    change: &ControlChange,
    ctx: &ControlCtx<'_>,
    base_actions: &[PageControl],
    dependency: Option<&Page>,
) -> Value {
    let anchor = find_control(base_actions, &change.anchor)
        .map(|action| action.name.as_str())
        .or_else(|| dependency?.action_name(&change.anchor))
        .unwrap_or(&change.anchor);
    let mut m = Map::new();
    m.insert("Anchor".into(), json!(anchor));
    m.insert("ChangeKind".into(), json!(change_kind(&change.kind)));
    insert_properties(&mut m, &change.properties, control_property_json);
    if !change.controls.is_empty() {
        m.insert("Actions".into(), actions_json(&change.controls, ctx));
    }
    Value::Object(m)
}

/// The controls and actions of a page, or of a report's request page.
fn insert_controls(m: &mut Map<String, Value>, obj: &EmitObject, ctx: &ControlCtx<'_>) {
    if !obj.page_controls.is_empty() {
        m.insert(
            "Controls".into(),
            Value::Array(
                obj.page_controls
                    .iter()
                    .map(|control| control_json(control, ctx))
                    .collect(),
            ),
        );
    }
    if !obj.page_actions.is_empty() {
        m.insert("Actions".into(), actions_json(&obj.page_actions, ctx));
    }
}

fn view_change_json(change: &ViewChange, ctx: &ControlCtx<'_>) -> Value {
    let mut m = Map::new();
    if !change.anchor.is_empty() {
        m.insert("Anchor".into(), json!(change.anchor));
    }
    m.insert("ChangeKind".into(), json!(change_kind(&change.kind)));
    m.insert("Views".into(), views_json(&change.views, ctx));
    Value::Object(m)
}

fn views_json(views: &[PageView], ctx: &ControlCtx<'_>) -> Value {
    Value::Array(views.iter().map(|view| view_json(view, ctx)).collect())
}

fn view_json(view: &PageView, ctx: &ControlCtx<'_>) -> Value {
    let mut m = Map::new();
    if !view.control_changes.is_empty() {
        m.insert(
            "ControlChanges".into(),
            Value::Array(
                view.control_changes
                    .iter()
                    .map(|change| control_change_json(change, ctx))
                    .collect(),
            ),
        );
    }
    insert_properties(&mut m, &view.properties, property_json);
    m.insert("Id".into(), json!(member_id_for(ctx.object_id, &view.name)));
    m.insert("Name".into(), json!(view.name));
    Value::Object(m)
}

fn actions_json(actions: &[PageControl], ctx: &ControlCtx<'_>) -> Value {
    Value::Array(
        actions
            .iter()
            .map(|action| action_json(action, ctx))
            .collect(),
    )
}

fn action_json(a: &PageControl, ctx: &ControlCtx<'_>) -> Value {
    let mut m = Map::new();
    let kind = action_kind(&a.keyword);
    if kind != 0 {
        m.insert("Kind".into(), json!(kind));
    }
    if !a.children.is_empty() {
        m.insert("Actions".into(), actions_json(&a.children, ctx));
    }
    if let (true, Some(target)) = (a.keyword == "actionref", &a.source_expr) {
        let target = unquote(target);
        let owner = if ctx.own_actions.contains(&target.to_lowercase()) {
            ctx.object_id
        } else {
            ctx.base_object_id
        };
        m.insert("TargetId".into(), json!(member_id_for(owner, &target)));
        m.insert("TargetName".into(), json!(target));
    }
    // `Visible` of an `actionref` takes a constant, not an expression.
    let property = if a.keyword == "actionref" {
        property_json
    } else {
        control_property_json
    };
    insert_properties(&mut m, &a.properties, property);
    m.insert("Id".into(), json!(member_id_for(ctx.object_id, &a.name)));
    m.insert("Name".into(), json!(a.name));
    Value::Object(m)
}

fn permission_json(p: &PermissionDecl, resolver: &Resolver) -> Value {
    let mut m = Map::new();
    let code = permission_object_code(&p.object_type);
    if code != 0 {
        m.insert("PermissionObject".into(), json!(code));
    }
    m.insert("Value".into(), json!(permission_value(&p.permission)));
    let name = p.object_name.unquote_identifier();
    // System (code 10) objects are platform built-ins, resolved from the
    // generated system-object table; every other kind resolves against the
    // project + referenced-app objects.
    let id = if code == 10 {
        al_syntax::language_data::system_object_id(&name).unwrap_or(0)
    } else {
        // Standard route checked: `type_keyword_kind` maps AL type keywords, not
        // permission object types, so the permission code is mapped here.
        permission_object_kind(code)
            .and_then(|kind| lookup(resolver, kind, &name))
            .map(|r| r.id)
            .unwrap_or(0)
    };
    m.insert("Id".into(), json!(id));
    Value::Object(m)
}

/// The object kind a `PermissionObjectType` code names (`Tabledata` and `Table`
/// both name a table). `System` (10) and unknown codes name no project object.
fn permission_object_kind(code: i32) -> Option<ObjectKind> {
    Some(match code {
        0 | 1 => ObjectKind::Table,
        3 => ObjectKind::Report,
        5 => ObjectKind::Codeunit,
        6 => ObjectKind::XmlPort,
        8 => ObjectKind::Page,
        9 => ObjectKind::Query,
        _ => return None,
    })
}

/// `PermissionObjectType` codes (RE'd from alc; not AL language data).
fn permission_object_code(t: &str) -> i32 {
    match t.to_ascii_lowercase().as_str() {
        "tabledata" => 0,
        "table" => 1,
        "report" => 3,
        "codeunit" => 5,
        "xmlport" => 6,
        "page" => 8,
        "query" => 9,
        "system" => 10,
        _ => 0,
    }
}

/// Permission flags bitmask. An uppercase letter is a direct grant, R=1, I=2,
/// M=4, D=8, X=16; a lowercase one is the indirect grant, the same bit shifted
/// left by 5 (r=32 ... x=512).
///
/// The shift is read off Microsoft's own packages: Base Application 26's
/// 16,816 permission-set grants use 55 distinct values, none sets a letter
/// both directly and indirectly, and the common ones decode to the familiar
/// `RIMD`, `Rimd` (449) and `Rm` (129). Folding case wrote `Rimd` as `RIMD`,
/// a direct grant the source never gave.
fn permission_value(perm: &str) -> i32 {
    perm.chars().fold(0, |acc, c| {
        let direct = match c.to_ascii_uppercase() {
            'R' => 1,
            'I' => 2,
            'M' => 4,
            'D' => 8,
            'X' => 16,
            _ => 0,
        };
        acc | if c.is_ascii_lowercase() {
            direct << 5
        } else {
            direct
        }
    })
}

/// Report / report-extension rendering layouts, in alc's `Layouts` shape:
/// `{ "Properties": [{Name,Value}…], "Name": … }` per `layout(...)`.
fn report_layouts_json(layouts: &[ReportLayout]) -> Value {
    Value::Array(
        layouts
            .iter()
            .map(|l| {
                let mut m = Map::new();
                if !l.properties.is_empty() {
                    m.insert(
                        "Properties".into(),
                        Value::Array(l.properties.iter().map(property_json).collect()),
                    );
                }
                m.insert("Name".into(), json!(l.name));
                Value::Object(m)
            })
            .collect(),
    )
}

fn report_labels_json(labels: &[String]) -> Value {
    Value::Array(
        labels
            .iter()
            .map(|name| json!({ "Id": member_id(name), "Name": name }))
            .collect(),
    )
}

/// An object's global variables, in alc's `Variables` shape.
fn variables_json(vars: &[VariableSymbol], resolver: &Resolver) -> Value {
    Value::Array(
        vars.iter()
            .map(|v| {
                let mut m = Map::new();
                m.insert(
                    "TypeDefinition".into(),
                    type_def_json(&v.type_name, resolver),
                );
                if v.is_protected {
                    m.insert("Protected".into(), json!(true));
                }
                m.insert("Name".into(), json!(v.name));
                Value::Object(m)
            })
            .collect(),
    )
}

/// Record each report dataitem by `(report name, dataitem name)`.
fn collect_base_dataitems(
    els: &[QueryElement],
    report: &str,
    owner: Option<&str>,
    depth: usize,
    map: &mut BaseDataItems,
) {
    for el in els {
        map.insert(
            (report.to_string(), el.name.to_lowercase()),
            BaseDataItem {
                table: el.related_table.clone().unwrap_or_default(),
                owner: owner.map(str::to_string),
                depth,
            },
        );
        collect_base_dataitems(&el.children, report, Some(&el.name), depth + 1, map);
    }
}

/// The type of a report column, when its source is a field of the dataitem's table.
fn column_type(source: Option<&str>, table: &str, field_types: &FieldTypes) -> String {
    source
        .and_then(|source| {
            field_types.get(&(
                table.to_lowercase(),
                source.unquote_identifier().to_lowercase(),
            ))
        })
        .cloned()
        .unwrap_or_else(|| "None".to_string())
}

/// `object_kind` is `Report` or `ReportExtension`, as the filter control's id
/// spells the object that declares the dataitem.
fn report_dataitem_json(
    el: &QueryElement,
    object_kind: &str,
    object_id: i32,
    owner: Option<&str>,
    depth: usize,
    field_types: &FieldTypes,
    resolver: &Resolver,
) -> Value {
    let mut m = Map::new();
    if let Some(owner) = owner {
        m.insert("OwningDataItemName".into(), json!(owner));
    }
    if let Some(rt) = &el.related_table {
        m.insert(
            "RelatedTable".into(),
            json!(qualified_object_name(rt, ObjectKind::Table, resolver)),
        );
    }
    if depth > 0 {
        m.insert("Indentation".into(), json!(depth));
    }
    // GetFilterControlId: member_id(Name + object kind + objectId).
    m.insert(
        "FilterControlId".into(),
        json!(member_id(&format!("{}{object_kind}{object_id}", el.name))),
    );
    let table = el.related_table.as_deref().unwrap_or_default();
    m.insert(
        "Columns".into(),
        Value::Array(
            el.columns
                .iter()
                .map(|QueryColumn { name, source, .. }| {
                    let ty = column_type(source.as_deref(), table, field_types);
                    json!({
                        "OwningDataItemName": el.name,
                        "TypeDefinition": type_def_json(&ty, resolver),
                        "Id": member_id(name),
                        "Name": name,
                    })
                })
                .collect(),
        ),
    );
    m.insert(
        "DataItems".into(),
        Value::Array(
            el.children
                .iter()
                .map(|child| {
                    report_dataitem_json(
                        child,
                        object_kind,
                        object_id,
                        Some(&el.name),
                        depth + 1,
                        field_types,
                        resolver,
                    )
                })
                .collect(),
        ),
    );
    insert_properties(&mut m, &el.properties, property_json);
    m.insert("Id".into(), json!(member_id(&el.name)));
    m.insert("Name".into(), json!(el.name));
    Value::Object(m)
}

/// Names bound to objects in referenced apps use alc's
/// `#<module-id-without-dashes>#<object-name>` archive representation.
fn qualified_object_name(name: &str, kind: ObjectKind, resolver: &Resolver) -> String {
    match lookup(resolver, kind, &name.unquote_identifier())
        .and_then(|reference| reference.module_id.as_deref())
    {
        Some(module_id) => format!("#{}#{}", module_id.replace('-', ""), name),
        None => name.to_string(),
    }
}

fn query_element_json(el: &QueryElement, resolver: &Resolver) -> Value {
    let mut m = Map::new();
    if let Some(rt) = &el.related_table {
        m.insert(
            "RelatedTable".into(),
            json!(qualified_object_name(rt, ObjectKind::Table, resolver)),
        );
    }
    m.insert(
        "DataItems".into(),
        Value::Array(
            el.children
                .iter()
                .map(|child| query_element_json(child, resolver))
                .collect(),
        ),
    );
    m.insert("Columns".into(), query_columns_json(&el.columns));
    m.insert("Filters".into(), query_columns_json(&el.filters));
    insert_properties(&mut m, &el.properties, property_json);
    m.insert("Id".into(), json!(member_id(&el.name)));
    m.insert("Name".into(), json!(el.name));
    Value::Object(m)
}

fn query_columns_json(columns: &[QueryColumn]) -> Value {
    Value::Array(
        columns
            .iter()
            .map(|column| {
                let mut m = Map::new();
                if let Some(source) = &column.source {
                    m.insert("SourceColumn".into(), json!(source));
                }
                insert_properties(&mut m, &column.properties, property_json);
                m.insert("Id".into(), json!(member_id(&column.name)));
                m.insert("Name".into(), json!(column.name));
                Value::Object(m)
            })
            .collect(),
    )
}

/// Add a `Properties` member when there are any.
fn insert_properties(
    m: &mut Map<String, Value>,
    properties: &[PropertyValue],
    value: impl Fn(&PropertyValue) -> Value,
) {
    if !properties.is_empty() {
        m.insert(
            "Properties".into(),
            Value::Array(properties.iter().map(value).collect()),
        );
    }
}

fn enum_value_json(
    v: &EnumValueSymbol,
    properties: &[PropertyValue],
    interfaces: Option<&[String]>,
    resolver: &Resolver,
) -> Value {
    let mut m = Map::new();
    // alc orders Ordinal (omitted when 0) before Properties.
    if v.ordinal != 0 {
        m.insert("Ordinal".into(), json!(v.ordinal));
    }
    insert_properties(&mut m, properties, |p| {
        if p.name.eq_ignore_ascii_case("Implementation") {
            json!({ "Name": p.name, "Value": implementation_ids(&p.value, interfaces, resolver) })
        } else {
            property_json(p)
        }
    });
    m.insert("Name".into(), json!(v.name));
    Value::Object(m)
}

fn property_json(p: &PropertyValue) -> Value {
    let value = if p.name.eq_ignore_ascii_case("OptionMembers") {
        // alc stores each option member unquoted (`" ",Red` → ` ,Red`).
        option_members(&p.value).join(",")
    } else {
        normalize_property_value(&p.value)
    };
    json!({ "Name": p.name, "Value": value })
}

/// The numbers of a page's `ODataKeyFields`, or the names as written when the
/// source table has no such field.
fn field_numbers(names: &str, page: &SymbolEntry, ctx: &SymbolRefCtx<'_>) -> String {
    let table = page
        .properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("SourceTable"))
        .map(|p| p.value.unquote_identifier().to_lowercase())
        .unwrap_or_default();
    split_unquoted(names, ',')
        .iter()
        .map(|name| {
            let field = name.trim().unquote_identifier().to_lowercase();
            SYSTEM_FIELD_IDS
                .iter()
                .find(|(system, _)| *system == field)
                .map(|(_, id)| *id)
                .or_else(|| ctx.field_ids.get(&(table.clone(), field)).copied())
                .map_or_else(|| name.trim().to_string(), |id| id.to_string())
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Fields the platform adds to every table.
const SYSTEM_FIELD_IDS: &[(&str, i32)] = &[
    ("systemid", 2_000_000_000),
    ("systemcreatedat", 2_000_000_001),
    ("systemcreatedby", 2_000_000_002),
    ("systemmodifiedat", 2_000_000_003),
    ("systemmodifiedby", 2_000_000_004),
];

/// Object-level property serialization. Object-reference properties that name
/// another object (`SourceTable`) are emitted as the resolved object id;
/// `IncludedPermissionSets` and `Customizations` keep each referenced name quoted-as-needed.
fn object_property_json(p: &PropertyValue, object: &SymbolEntry, ctx: &SymbolRefCtx<'_>) -> Value {
    let resolver = ctx.resolver;
    if ["DefaultImplementation", "UnknownValueImplementation"]
        .iter()
        .any(|name| p.name.eq_ignore_ascii_case(name))
    {
        let interfaces = implemented_interfaces(object, ctx);
        return json!({
            "Name": p.name,
            "Value": implementation_ids(&p.value, interfaces, resolver),
        });
    }
    if p.name.eq_ignore_ascii_case("ODataKeyFields") {
        return json!({ "Name": p.name, "Value": field_numbers(&p.value, object, ctx) });
    }
    if p.name.eq_ignore_ascii_case("SourceTable") {
        let name = p.value.unquote_identifier();
        if let Some(r) = lookup(resolver, ObjectKind::Table, &name) {
            return json!({ "Name": p.name, "Value": r.id.to_string() });
        }
    }
    if p.name.eq_ignore_ascii_case("ApplicationArea") {
        // Object-level ApplicationArea is `#`-prefixed, like the control-level one.
        return json!({ "Name": p.name, "Value": format!("#{}", p.value) });
    }
    if ["IncludedPermissionSets", "Customizations"]
        .iter()
        .any(|name| p.name.eq_ignore_ascii_case(name))
    {
        // A list of object names, each quoted only when it is not a bare
        // identifier (alc keeps `"PS A",PSC`).
        let value = split_unquoted(&p.value, ',')
            .iter()
            .map(|name| {
                let name = name.trim().unquote_identifier();
                if needs_quoting(&name) {
                    format!("\"{name}\"")
                } else {
                    name.into_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        return json!({ "Name": p.name, "Value": value });
    }
    property_json(p)
}

fn attribute_json(a: &AttributeSymbol) -> Value {
    let mut m = Map::new();
    m.insert("Name".into(), json!(a.name));
    if !a.arguments.is_empty() {
        let args: Vec<Value> = a
            .arguments
            .iter()
            .map(|arg| json!({ "Value": normalize_attr_value(arg) }))
            .collect();
        m.insert("Arguments".into(), Value::Array(args));
    }
    Value::Object(m)
}

/// alc's `TypeDefinition`: `Name` (with a text length), then whichever of
/// `Subtype`, `Temporary`, `ArrayDimensions`, `TypeArguments` and
/// `OptionMembers` the type has.
fn type_def_json(type_text: &str, resolver: &Resolver) -> Value {
    shape_json(&TypeShape::parse(type_text), resolver)
}

fn shape_json(shape: &TypeShape, resolver: &Resolver) -> Value {
    let mut m = Map::new();
    m.insert("Name".into(), json!(shape.name));
    if let Some(subject) = &shape.subject {
        let found = lookup_subject(resolver, shape);
        let mut st = Map::new();
        // A subtype from a referenced app records the defining module first.
        if let Some(module_id) = found.and_then(|r| r.module_id.as_deref()) {
            st.insert("ModuleId".into(), json!(module_id));
        }
        let name = found
            .map(|r| r.name.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| subject.object_name());
        if let Some(name) = name {
            st.insert("Name".into(), json!(name));
        }
        // alc emits Subtype.Id for objects with a declared id (Enum/Record/…) but
        // not for interfaces.
        let id = match (found, subject) {
            (Some(found), _) => found.id,
            (None, TypeSubject::Id(id)) => *id,
            (None, TypeSubject::Name(_)) => 0,
        };
        if id != 0 {
            st.insert("Id".into(), json!(id));
        }
        m.insert("Subtype".into(), Value::Object(st));
    }
    // alc writes an array with its element's name and subtype only.
    if !shape.dimensions.is_empty() {
        m.insert("ArrayDimensions".into(), json!(shape.dimensions));
        return Value::Object(m);
    }
    if shape.temporary {
        m.insert("Temporary".into(), json!(true));
    }
    if !shape.arguments.is_empty() {
        m.insert(
            "TypeArguments".into(),
            Value::Array(
                shape
                    .arguments
                    .iter()
                    .map(|argument| shape_json(argument, resolver))
                    .collect(),
            ),
        );
    }
    if shape.name == "Option" {
        m.insert("OptionMembers".into(), json!(shape.option_members));
    }
    Value::Object(m)
}

/// Boolean property values serialise as `"1"`/`"0"` in `SymbolReference.json`.
fn normalize_property_value(v: &str) -> String {
    match v.to_ascii_lowercase().as_str() {
        "true" => "1".to_string(),
        "false" => "0".to_string(),
        _ => v.to_string(),
    }
}

/// alc writes an attribute argument's value: a string without its quotes, a
/// boolean capitalised (`false` → `False`).
fn normalize_attr_value(v: &str) -> String {
    match v.to_ascii_lowercase().as_str() {
        "true" => return "True".to_string(),
        "false" => return "False".to_string(),
        _ => {}
    }
    v.strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .map_or_else(|| v.to_string(), |inner| inner.replace("''", "'"))
}
