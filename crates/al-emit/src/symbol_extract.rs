//! Extract `SymbolReference.json` objects from AL parse trees.

use tree_sitter::{Node, Tree};

use al_symbols::model::{
    AttributeSymbol, EnumValueSymbol, FieldSymbol, KeySymbol, MethodSymbol, ObjectKind,
    ParameterSymbol, PropertyValue, SymbolEntry, VariableSymbol,
};
use al_syntax::{AlParser, IdentifierText};

use super::doc_comments::{DocCommentReader, DocMember};
use super::translation::ObjectTexts;
use super::type_text::TypeShape;

/// A query `dataitem` (element) and its columns/nested dataitems.
#[derive(Debug, Clone, Default)]
pub struct QueryElement {
    pub name: String,
    /// The dataitem's source table (`RelatedTable`).
    pub related_table: Option<String>,
    pub columns: Vec<QueryColumn>,
    /// Query filters. A report dataitem has none.
    pub filters: Vec<QueryColumn>,
    pub properties: Vec<PropertyValue>,
    pub children: Vec<QueryElement>,
}

/// A `column(Name; Source)` or `filter(Name; Source)` of a dataitem.
#[derive(Debug, Clone, Default)]
pub struct QueryColumn {
    pub name: String,
    /// `None` for a column that counts rows (`column(Total) { Method = Count; }`).
    pub source: Option<String>,
    pub properties: Vec<PropertyValue>,
}

/// A page view (`view(Name) { … }`).
#[derive(Debug, Clone, Default)]
pub struct PageView {
    pub name: String,
    pub properties: Vec<PropertyValue>,
    /// Changes the view makes to the page's layout.
    pub control_changes: Vec<ControlChange>,
}

/// A group of view changes in a page extension (`addfirst { view(…) { … } }`).
#[derive(Debug, Clone, Default)]
pub struct ViewChange {
    pub kind: String,
    /// The view the change is relative to. Empty for `addfirst` and `addlast`.
    pub anchor: String,
    pub views: Vec<PageView>,
}

/// The parts of a report's `requestpage` next to its controls and actions.
#[derive(Debug, Clone, Default)]
pub struct RequestPage {
    pub properties: Vec<PropertyValue>,
    pub variables: Vec<VariableSymbol>,
    pub methods: Vec<MethodSymbol>,
    /// Whether each of `methods` is `internal`.
    pub internal_methods: Vec<bool>,
}

/// One page control or action node (area / group / field / action / …).
#[derive(Debug, Clone, Default)]
pub struct PageControl {
    /// The AL keyword (`area`, `group`, `field`, `part`, `action`, …).
    pub keyword: String,
    pub name: String,
    /// What follows the name: a field's source expression (`Rec."No."`), the
    /// target of an `actionref`, the add-in of a `usercontrol`.
    pub source_expr: Option<String>,
    pub properties: Vec<PropertyValue>,
    pub children: Vec<PageControl>,
    /// The `actions` of a cue group.
    pub actions: Vec<PageControl>,
}

/// A page/report extension change operation (`addlast(Anchor) { … }`).
#[derive(Debug, Clone, Default)]
pub struct ControlChange {
    /// The change keyword (`add`, `addfirst`, `addlast`, `modify`, …).
    pub kind: String,
    pub anchor: String,
    /// Properties assigned directly by `modify(...) { ... }`.
    ///
    /// These do not appear as added controls in SymbolReference.json, but the
    /// verifier needs them to reject page-customization property kinds that
    /// Microsoft's compiler does not permit.
    pub properties: Vec<PropertyValue>,
    /// Names after the anchor, in the order of a move directive.
    pub moved_names: Vec<String>,
    /// Added controls (for add operations).
    pub controls: Vec<PageControl>,
}

/// A report-extension dataset change operation (`add(Item) { column(...) }`).
#[derive(Debug, Clone, Default)]
pub struct DatasetChange {
    /// The change keyword (`add`, `modify`, …).
    pub kind: String,
    /// The anchor dataitem/column it targets.
    pub anchor: String,
    pub columns: Vec<QueryColumn>,
    /// Added dataitems (recursive).
    pub dataitems: Vec<QueryElement>,
}

/// A report rendering layout (`layout(MyLayout) { Type = RDLC; LayoutFile = '…'; }`).
#[derive(Debug, Clone, Default)]
pub struct ReportLayout {
    pub name: String,
    /// The layout's declared properties (`Type`, `LayoutFile`, `Caption`, …).
    pub properties: Vec<PropertyValue>,
}

/// One permission clause in a permissionset (`tabledata "X" = RIMD`).
#[derive(Debug, Clone)]
pub struct PermissionDecl {
    /// `tabledata` / `table` / `codeunit` / `page` / …
    pub object_type: String,
    pub object_name: String,
    /// `RIMD` / `X` / `RIMDX` / …
    pub permission: String,
}

/// An extracted object plus the source file it came from (alc records this as
/// `ReferenceSourceFileName`).
#[derive(Debug, Clone)]
pub struct EmitObject {
    pub entry: SymbolEntry,
    pub source_file: String,
    /// The parsed source snapshot this object was extracted from.  Keeping it
    /// alongside the symbol entry lets the native verifier inspect procedure
    /// bodies without reparsing a potentially different file revision.
    pub source_text: String,
    /// The file has a `#define` or `#undef`, whose symbols `source_text` can
    /// depend on without containing them.
    pub file_defines_symbols: bool,
    /// Object declaration range in 0-based UTF-16 coordinates. Native build
    /// diagnostics use this instead of collapsing structural errors to 1:1.
    pub source_range: al_syntax::SyntaxRange,
    /// Per-enum-value properties (e.g. a value's `Caption`), parallel to
    /// `entry.enum_values`. Held here rather than on the shared
    /// `EnumValueSymbol` model to avoid churn across unrelated readers.
    pub enum_value_properties: Vec<Vec<PropertyValue>>,
    /// Query dataitems/columns (queries only) — not modelled in `SymbolEntry`.
    pub query_elements: Vec<QueryElement>,
    /// Permission clauses (permissionsets only).
    pub permissions: Vec<PermissionDecl>,
    /// Page layout controls (pages / pageextensions).
    pub page_controls: Vec<PageControl>,
    /// Page actions (pages; the request page of a report).
    pub page_actions: Vec<PageControl>,
    /// Properties and variables of a report's request page.
    pub request_page: RequestPage,
    /// Layout change operations (pageextensions; reportextension request page).
    pub control_changes: Vec<ControlChange>,
    /// Action change operations (pageextensions).
    pub action_changes: Vec<ControlChange>,
    /// Page views (pages).
    pub views: Vec<PageView>,
    /// View changes (pageextensions and pagecustomizations).
    pub view_changes: Vec<ViewChange>,
    /// Dataset change operations (reportextensions).
    pub dataset_changes: Vec<DatasetChange>,
    /// Rendering layouts (reports / reportextensions).
    pub report_layouts: Vec<ReportLayout>,
    /// Names of the report labels (`labels { Name = 'text'; }`).
    pub report_labels: Vec<String>,
    /// Table field groups (`fieldgroups { fieldgroup(...) }`).
    pub field_groups: Vec<KeySymbol>,
    /// Whether each of `entry.methods` is `internal`.
    pub internal_methods: Vec<bool>,
    /// The `event` declarations of a control add-in.
    pub add_in_events: Vec<MethodSymbol>,
    /// The texts of the object for the translation files.
    pub texts: ObjectTexts,
    /// The declarations with documentation comments.
    pub doc_members: Vec<DocMember>,
}

/// `source` with everything outside `range` blanked, newlines kept.
///
/// The verifier reads an object's `source_text` line by line and maps byte
/// offsets in it to file positions. With the whole file there, every check
/// ran once per object in a multi-object file (one error six times) and
/// could attribute one object's code to another. Blanking keeps the offsets
/// and line numbers of the object's own code unchanged.
fn object_view(source: &str, range: std::ops::Range<usize>) -> String {
    source
        .char_indices()
        .map(|(index, ch)| {
            if range.contains(&index) || ch == '\n' || ch == '\r' {
                ch
            } else {
                ' '
            }
        })
        .collect()
}

/// Extract every top-level object declared in `source`. `source_file` is the
/// in-`.app` archive path recorded on each object (e.g. `src/Lib.al`).
pub fn extract_objects(source: &str, source_file: &str) -> Vec<EmitObject> {
    let result = AlParser::parse_quick(source);
    extract_objects_from_tree(source, source_file, &result.tree)
}

/// Extract top-level objects from an existing parse tree.
///
/// The verified build path parses every file once, checks that tree for syntax
/// errors, then passes the same snapshot here. Keeping this entry point avoids
/// paying for a second parse and, more importantly, prevents verification and
/// emission from observing different source snapshots.
pub fn extract_objects_from_tree(source: &str, source_file: &str, tree: &Tree) -> Vec<EmitObject> {
    let src = source.as_bytes();
    let root = tree.root_node();
    let namespace = {
        let mut cursor = root.walk();
        let value = root
            .children(&mut cursor)
            .find(|child| {
                child.kind() == "namespace_or_using_declaration"
                    && child
                        .child_by_field_name("keyword")
                        .is_some_and(|keyword| text(keyword, src).eq_ignore_ascii_case("namespace"))
            })
            .and_then(|declaration| declaration.child_by_field_name("name"))
            .map(|name| text(name, src))
            .unwrap_or_default();
        value
    };
    let doc_comments = DocCommentReader::new(tree, src, namespace);
    let file_defines_symbols = al_syntax::preprocessor::defines_symbols(source);
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "object_declaration" {
            if let Some(mut ex) = extract_object(child, src) {
                ex.entry.namespace = namespace.to_string();
                let doc_members = doc_comments.members(child, ex.entry.kind, &ex.entry.name);
                out.push(EmitObject {
                    entry: ex.entry,
                    source_file: source_file.to_string(),
                    source_text: object_view(source, child.byte_range()),
                    file_defines_symbols,
                    source_range: al_syntax::ts_range_to_syntax(&child.range(), src),
                    enum_value_properties: ex.enum_value_properties,
                    query_elements: ex.query_elements,
                    permissions: ex.permissions,
                    page_controls: ex.page_controls,
                    page_actions: ex.page_actions,
                    control_changes: ex.control_changes,
                    action_changes: ex.action_changes,
                    views: ex.views,
                    view_changes: ex.view_changes,
                    request_page: ex.request_page,
                    dataset_changes: ex.dataset_changes,
                    report_layouts: ex.report_layouts,
                    report_labels: ex.report_labels,
                    field_groups: ex.field_groups,
                    internal_methods: ex.internal_methods,
                    add_in_events: ex.add_in_events,
                    texts: ex.texts,
                    doc_members,
                });
            }
        }
    }
    out
}

#[derive(Default)]
struct ExtractedObject {
    entry: SymbolEntry,
    enum_value_properties: Vec<Vec<PropertyValue>>,
    query_elements: Vec<QueryElement>,
    permissions: Vec<PermissionDecl>,
    page_controls: Vec<PageControl>,
    page_actions: Vec<PageControl>,
    control_changes: Vec<ControlChange>,
    action_changes: Vec<ControlChange>,
    views: Vec<PageView>,
    view_changes: Vec<ViewChange>,
    request_page: RequestPage,
    dataset_changes: Vec<DatasetChange>,
    report_layouts: Vec<ReportLayout>,
    report_labels: Vec<String>,
    field_groups: Vec<KeySymbol>,
    internal_methods: Vec<bool>,
    add_in_events: Vec<MethodSymbol>,
    texts: ObjectTexts,
}

fn extract_object(node: Node, src: &[u8]) -> Option<ExtractedObject> {
    let kind_str = node
        .child_by_field_name("kind")
        .map(|k| {
            let raw = k.kind();
            if raw == "object_keyword" {
                text(k, src).to_lowercase()
            } else {
                raw.strip_prefix("kw_").unwrap_or(raw).to_string()
            }
        })
        .unwrap_or_default();
    let kind = kind_str.parse::<ObjectKind>().ok()?;

    let id = node
        .child_by_field_name("id")
        .and_then(|n| text(n, src).parse::<i32>().ok())
        .unwrap_or(0);
    let name = al_syntax::extract_object_name(node, src).unwrap_or_default();

    let body = node.child_by_field_name("body");

    let mut entry = SymbolEntry {
        kind,
        id,
        name,
        ..Default::default()
    };
    let mut enum_value_props: Vec<Vec<PropertyValue>> = Vec::new();
    let mut query_elements: Vec<QueryElement> = Vec::new();
    let mut permissions: Vec<PermissionDecl> = Vec::new();
    let mut page_controls: Vec<PageControl> = Vec::new();
    let mut page_actions: Vec<PageControl> = Vec::new();
    let mut control_changes: Vec<ControlChange> = Vec::new();
    let mut dataset_changes: Vec<DatasetChange> = Vec::new();
    let mut report_layouts: Vec<ReportLayout> = Vec::new();
    let mut field_groups: Vec<KeySymbol> = Vec::new();
    let mut action_changes: Vec<ControlChange> = Vec::new();
    let mut views: Vec<PageView> = Vec::new();
    let mut view_changes: Vec<ViewChange> = Vec::new();
    let mut request_page = RequestPage::default();
    let mut report_labels: Vec<String> = Vec::new();
    let mut internal_methods: Vec<bool> = Vec::new();
    let mut add_in_events: Vec<MethodSymbol> = Vec::new();
    let mut texts = ObjectTexts::default();

    // The grammar uses `implements_clause` for BOTH `extends` (extension target)
    // and `implements` (interfaces); the leading keyword disambiguates.
    let mut c = node.walk();
    let mut in_interface_list = false;
    for child in node.children(&mut c) {
        // The clause holds the first interface. The others follow it as plain
        // names between commas.
        if in_interface_list
            && matches!(
                child.kind(),
                "name" | "name_or_keyword" | "identifier" | "quoted_identifier"
            )
        {
            entry.implements.push(text(child, src).to_string());
        }
        if child.kind() != "implements_clause" {
            continue;
        }
        // `extends` (extensions) and `customizes` (page customizations) both name
        // a base object; `implements` names interfaces.
        let is_extends = child_of_kind(child, "metadata_keyword")
            .map(|k| {
                let kw = text(k, src);
                kw.eq_ignore_ascii_case("extends") || kw.eq_ignore_ascii_case("customizes")
            })
            .unwrap_or(false);
        in_interface_list = !is_extends;
        let mut ic = child.walk();
        for n in child.children(&mut ic) {
            if n.kind() == "name" || n.kind() == "name_or_keyword" {
                if is_extends {
                    entry.extends = Some(unquote(text(n, src)));
                } else {
                    // Interface names are recorded verbatim (with quotes).
                    entry.implements.push(text(n, src).to_string());
                }
            }
        }
    }

    if let Some(body) = body {
        match kind {
            ObjectKind::Table | ObjectKind::TableExtension => {
                entry.fields = extract_table_fields(body, src);
                entry.keys = extract_table_keys(body, src);
                field_groups = extract_field_groups(body, src);
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::Codeunit => {
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::Interface => {
                entry.methods = extract_methods(body, src);
            }
            ObjectKind::Enum | ObjectKind::EnumExtension => {
                let (values, props) = extract_enum_values(body, src);
                entry.enum_values = values;
                enum_value_props = props;
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::Query => {
                query_elements = extract_query_elements(body, src);
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::Page => {
                page_controls = section_with_keyword(body, src, "layout")
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_page_nodes(b, src, 0))
                    .unwrap_or_default();
                page_actions = section_with_keyword(body, src, "actions")
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_page_nodes(b, src, 0))
                    .unwrap_or_default();
                views = views_body(body, src)
                    .map(|b| extract_views(b, src))
                    .unwrap_or_default();
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::PageExtension | ObjectKind::PageCustomization => {
                control_changes = section_with_keyword(body, src, "layout")
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_control_changes(b, src))
                    .unwrap_or_default();
                action_changes = section_with_keyword(body, src, "actions")
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_control_changes(b, src))
                    .unwrap_or_default();
                view_changes = views_body(body, src)
                    .map(|b| extract_view_changes(b, src))
                    .unwrap_or_default();
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::Report => {
                query_elements = extract_dataitems_in_section(body, src, "dataset");
                if let Some(page) = section_with_keyword(body, src, "requestpage")
                    .and_then(|s| s.child_by_field_name("body"))
                {
                    let nodes = |section| {
                        section_with_keyword(page, src, section)
                            .and_then(|s| s.child_by_field_name("body"))
                            .map(|b| extract_page_nodes(b, src, 0))
                            .unwrap_or_default()
                    };
                    page_controls = nodes("layout");
                    page_actions = nodes("actions");
                    let methods = extract_methods(page, src);
                    request_page = RequestPage {
                        properties: extract_object_properties(page, src),
                        variables: extract_global_variables(page, src),
                        internal_methods: methods.iter().map(|method| method.is_internal).collect(),
                        methods,
                    };
                }
                report_layouts = extract_report_layouts(body, src);
                report_labels = extract_report_labels(body, src);
                entry.variables = extract_global_variables(body, src);
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::ReportExtension => {
                dataset_changes = section_with_keyword(body, src, "dataset")
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_dataset_changes(b, src))
                    .unwrap_or_default();
                control_changes = section_with_keyword(body, src, "requestpage")
                    .and_then(|s| s.child_by_field_name("body"))
                    .and_then(|rb| section_with_keyword(rb, src, "layout"))
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_control_changes(b, src))
                    .unwrap_or_default();
                report_layouts = extract_report_layouts(body, src);
                report_labels = extract_report_labels(body, src);
                entry.variables = extract_global_variables(body, src);
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
            ObjectKind::PermissionSet | ObjectKind::PermissionSetExtension => {
                permissions = extract_permissions(body, src);
                // The `Permissions` property is emitted as the Permissions array,
                // not as a plain property.
                entry.properties = extract_object_properties(body, src)
                    .into_iter()
                    .filter(|p| !p.name.eq_ignore_ascii_case("Permissions"))
                    .collect();
            }
            _ => {
                entry.methods = extract_methods(body, src);
                entry.properties = extract_object_properties(body, src);
            }
        }
        // alc records an object's `var` section under `Variables` whatever the
        // object kind. Report and ReportExtension set it above and would
        // otherwise be overwritten with the same value.
        if entry.variables.is_empty() {
            entry.variables = extract_global_variables(body, src);
        }
        internal_methods = entry
            .methods
            .iter()
            .map(|method| method.is_internal)
            .collect();
        let mut cursor = body.walk();
        add_in_events = body
            .children(&mut cursor)
            .filter(|child| child.kind() == "event_declaration")
            .map(|event| extract_procedure(event, src))
            .collect();
        texts = super::translation::extract(body, src, kind, &entry.name);
    }
    Some(ExtractedObject {
        entry,
        enum_value_properties: enum_value_props,
        query_elements,
        permissions,
        page_controls,
        page_actions,
        control_changes,
        action_changes,
        views,
        view_changes,
        request_page,
        dataset_changes,
        report_layouts,
        report_labels,
        field_groups,
        internal_methods,
        add_in_events,
        texts,
    })
}

/// Whether a keyword is a page/report extension change operation.
pub(crate) fn is_change_keyword(kw: &str) -> bool {
    is_move_keyword(kw)
        || matches!(
            kw,
            "add" | "addfirst" | "addlast" | "addbefore" | "addafter" | "modify"
        )
}

pub(crate) fn is_move_keyword(kw: &str) -> bool {
    matches!(kw, "movefirst" | "movelast" | "movebefore" | "moveafter")
}

/// The body of a page's `views { … }`.
fn views_body<'a>(body: Node<'a>, src: &[u8]) -> Option<Node<'a>> {
    section_with_keyword(body, src, "views").and_then(|s| s.child_by_field_name("body"))
}

/// The sections directly inside `body`, each with its lower case keyword.
fn keyword_sections<'a>(body: Node<'a>, src: &[u8]) -> Vec<(String, Node<'a>)> {
    let mut c = body.walk();
    body.children(&mut c)
        .filter(|child| child.kind() == "object_section")
        .map(|child| {
            let keyword = child
                .child_by_field_name("keyword")
                .map(|k| text(k, src).to_ascii_lowercase())
                .unwrap_or_default();
            (keyword, child)
        })
        .collect()
}

/// The first name in a section's parentheses (`view(Name)`).
fn section_name(section: Node, src: &[u8]) -> String {
    child_of_kind(section, "parenthesized_block")
        .map(|p| paren_parts(p, src))
        .and_then(|p| p.first().map(|s| unquote(s)))
        .unwrap_or_default()
}

/// Extract each `view(Name) { … }` directly inside `body`.
fn extract_views(body: Node, src: &[u8]) -> Vec<PageView> {
    keyword_sections(body, src)
        .into_iter()
        .filter(|(keyword, _)| keyword == "view")
        .map(|(_, section)| {
            let inner = section.child_by_field_name("body");
            PageView {
                name: section_name(section, src),
                properties: inner
                    .map(|b| extract_object_properties(b, src))
                    .unwrap_or_default(),
                control_changes: inner
                    .and_then(|b| section_with_keyword(b, src, "layout"))
                    .and_then(|s| s.child_by_field_name("body"))
                    .map(|b| extract_control_changes(b, src))
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// Extract `views { addfirst { view(Name) { … } } }` of a page extension.
fn extract_view_changes(body: Node, src: &[u8]) -> Vec<ViewChange> {
    keyword_sections(body, src)
        .into_iter()
        .filter(|(keyword, _)| is_change_keyword(keyword))
        .map(|(kind, section)| ViewChange {
            kind,
            anchor: section_name(section, src),
            views: section
                .child_by_field_name("body")
                .map(|b| extract_views(b, src))
                .unwrap_or_default(),
        })
        .collect()
}

/// The names in a report's `labels { Name = 'text'; }`.
fn extract_report_labels(body: Node, src: &[u8]) -> Vec<String> {
    section_with_keyword(body, src, "labels")
        .and_then(|s| s.child_by_field_name("body"))
        .map(|b| extract_object_properties(b, src))
        .unwrap_or_default()
        .into_iter()
        .map(|label| unquote(&label.name))
        .collect()
}

fn extract_control_changes(layout_body: Node, src: &[u8]) -> Vec<ControlChange> {
    let mut out = Vec::new();
    let mut c = layout_body.walk();
    for child in layout_body.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let kw = child
            .child_by_field_name("keyword")
            .map(|k| text(k, src).to_ascii_lowercase())
            .unwrap_or_default();
        if !is_change_keyword(&kw) {
            continue;
        }
        let parts = child_of_kind(child, "parenthesized_block")
            .map(|p| paren_parts(p, src))
            .unwrap_or_default();
        let anchor = parts.first().map(|s| unquote(s)).unwrap_or_default();
        let moved_names = if is_move_keyword(&kw) {
            parts.iter().skip(1).map(|s| unquote(s)).collect()
        } else {
            Vec::new()
        };
        let body = child.child_by_field_name("body");
        let properties = body
            .map(|body| extract_object_properties(body, src))
            .unwrap_or_default();
        let controls = body
            .map(|b| extract_page_nodes(b, src, 0))
            .unwrap_or_default();
        out.push(ControlChange {
            kind: kw,
            moved_names,
            anchor,
            properties,
            controls,
        });
    }
    out
}

/// Extract `rendering { layout(Name) { props } }` entries from a report body.
fn extract_report_layouts(body: Node, src: &[u8]) -> Vec<ReportLayout> {
    let Some(rendering) =
        section_with_keyword(body, src, "rendering").and_then(|s| s.child_by_field_name("body"))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut c = rendering.walk();
    for child in rendering.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let kw = child
            .child_by_field_name("keyword")
            .map(|k| text(k, src).to_ascii_lowercase())
            .unwrap_or_default();
        if kw != "layout" {
            continue;
        }
        let name = child_of_kind(child, "parenthesized_block")
            .map(|p| paren_parts(p, src))
            .and_then(|p| p.first().map(|s| unquote(s)))
            .unwrap_or_default();
        let properties = child
            .child_by_field_name("body")
            .map(|b| extract_object_properties(b, src))
            .unwrap_or_default();
        out.push(ReportLayout { name, properties });
    }
    out
}

fn extract_dataset_changes(dataset_body: Node, src: &[u8]) -> Vec<DatasetChange> {
    let mut out = Vec::new();
    let mut c = dataset_body.walk();
    for child in dataset_body.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let kw = child
            .child_by_field_name("keyword")
            .map(|k| text(k, src).to_ascii_lowercase())
            .unwrap_or_default();
        if !is_change_keyword(&kw) {
            continue;
        }
        let anchor = child_of_kind(child, "parenthesized_block")
            .map(|p| paren_parts(p, src))
            .and_then(|p| p.first().map(|s| unquote(s)))
            .unwrap_or_default();
        let mut columns = Vec::new();
        let mut dataitems = Vec::new();
        if let Some(body) = child.child_by_field_name("body") {
            let mut bc = body.walk();
            for sub in body.children(&mut bc) {
                if sub.kind() != "object_section" {
                    continue;
                }
                let skw = sub
                    .child_by_field_name("keyword")
                    .map(|k| text(k, src).to_ascii_lowercase())
                    .unwrap_or_default();
                match skw.as_str() {
                    "column" => columns.push(extract_column(sub, src)),
                    "dataitem" => dataitems.push(extract_dataitem(sub, src, 0)),
                    _ => {}
                }
            }
        }
        out.push(DatasetChange {
            kind: kw,
            anchor,
            columns,
            dataitems,
        });
    }
    out
}

/// The control/action keywords (containers + leaves) we descend into.
fn is_page_node_keyword(kw: &str) -> bool {
    matches!(
        kw,
        "area"
            | "group"
            | "cuegroup"
            | "repeater"
            | "fixed"
            | "grid"
            | "part"
            | "systempart"
            | "chartpart"
            | "field"
            | "label"
            | "usercontrol"
            | "action"
            | "separator"
            | "actionref"
            | "systemaction"
            | "customaction"
            | "fileuploadaction"
    )
}

/// How deep page controls and data items nest in the extracted symbols. A
/// control or data item at this depth is kept without its children. Each
/// level is a native call, so a file with thousands of nested `group` or
/// `dataitem` blocks would otherwise overflow the thread stack. AL code
/// written by hand stays far below it.
pub(crate) const MAX_NESTING: usize = 64;

fn extract_page_nodes(parent_body: Node, src: &[u8], depth: usize) -> Vec<PageControl> {
    let mut out = Vec::new();
    if depth >= MAX_NESTING {
        return out;
    }
    let mut c = parent_body.walk();
    for child in parent_body.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let kw = child
            .child_by_field_name("keyword")
            .map(|k| text(k, src).to_ascii_lowercase())
            .unwrap_or_default();
        if is_page_node_keyword(&kw) {
            out.push(extract_page_node(child, &kw, src, depth));
        }
    }
    out
}

fn extract_page_node(section: Node, keyword: &str, src: &[u8], depth: usize) -> PageControl {
    // parenthesized_block: `(Name)` for containers, `(Name; <expr tokens>)` for
    // fields. The expression is the tokens after the first `;`.
    let mut name = String::new();
    let mut expr_tokens: Vec<String> = Vec::new();
    let mut seen_semi = false;
    if let Some(pblock) = child_of_kind(section, "parenthesized_block") {
        let mut pc = pblock.walk();
        for tok in pblock.children(&mut pc) {
            match tok.kind() {
                "(" | ")" => {}
                "semicolon" if !seen_semi => seen_semi = true,
                _ if !seen_semi => name = unquote(text(tok, src)),
                _ => expr_tokens.push(text(tok, src).to_string()),
            }
        }
    }
    let source_expr = if expr_tokens.is_empty() {
        None
    } else {
        Some(expr_tokens.join(""))
    };
    let body = section.child_by_field_name("body");
    let properties = body
        .map(|b| extract_object_properties(b, src))
        .unwrap_or_default();
    let children = body
        .map(|b| extract_page_nodes(b, src, depth + 1))
        .unwrap_or_default();
    let actions = body
        .and_then(|b| section_with_keyword(b, src, "actions"))
        .and_then(|s| s.child_by_field_name("body"))
        .map(|b| extract_page_nodes(b, src, depth + 1))
        .unwrap_or_default();
    PageControl {
        keyword: keyword.to_string(),
        name,
        source_expr,
        properties,
        children,
        actions,
    }
}

fn extract_global_variables(body: Node, src: &[u8]) -> Vec<VariableSymbol> {
    let mut out = Vec::new();
    let mut c = body.walk();
    for child in body.children(&mut c) {
        if child.kind() != "object_var_section" {
            continue;
        }
        let is_protected = has_modifier(child, src, "protected");
        let mut vc = child.walk();
        for v in child.children(&mut vc) {
            if v.kind() != "object_variable_declaration" {
                continue;
            }
            let label = child_of_kind(v, "label_declaration");
            let decl = label
                .or_else(|| child_of_kind(v, "regular_variable_declaration"))
                .unwrap_or(v);
            let type_name = if label.is_some() {
                "Label".to_string()
            } else {
                decl.child_by_field_name("type")
                    .or_else(|| child_of_kind(decl, "type_reference"))
                    .map(|t| extract_type_reference(t, src))
                    .unwrap_or_default()
            };
            for name in declared_names(decl, src) {
                out.push(VariableSymbol {
                    name,
                    type_name: type_name.clone(),
                    is_protected,
                });
            }
        }
    }
    out
}

/// Every name of a variable declaration (`First, Second: Integer`).
pub(crate) fn declared_names(declaration: Node, src: &[u8]) -> Vec<String> {
    let mut cursor = declaration.walk();
    declaration
        .children_by_field_name("name", &mut cursor)
        .map(|name| unquote(text(name, src)))
        .filter(|name| !name.is_empty())
        .collect()
}

/// Whether a declaration has the access modifier `modifier`.
fn has_modifier(declaration: Node, src: &[u8], modifier: &str) -> bool {
    let mut cursor = declaration.walk();
    let found = declaration.children(&mut cursor).any(|child| {
        (child.kind() == "member_modifier" || child.kind().starts_with("kw_"))
            && text(child, src).trim().eq_ignore_ascii_case(modifier)
    });
    found
}

fn extract_permissions(body: Node, src: &[u8]) -> Vec<PermissionDecl> {
    let mut c = body.walk();
    let mut tokens: Vec<(String, String)> = Vec::new();
    for child in body.children(&mut c) {
        if child.kind() != "property_assignment" {
            continue;
        }
        let is_perms = child
            .child_by_field_name("name")
            .map(|n| text(n, src).eq_ignore_ascii_case("Permissions"))
            .unwrap_or(false);
        if !is_perms {
            continue;
        }
        let mut pc = child.walk();
        if pc.goto_first_child() {
            loop {
                if pc.field_name() == Some("value") {
                    let n = pc.node();
                    tokens.push((n.kind().to_string(), text(n, src).to_string()));
                }
                if !pc.goto_next_sibling() {
                    break;
                }
            }
        }
        break;
    }

    // Split the token stream on commas into `objtype name = perms` clauses.
    let mut out = Vec::new();
    for group in tokens.split(|(k, _)| k == "comma") {
        // Drop the `=` operator; the remaining tokens are objtype, name, perms.
        let parts: Vec<&(String, String)> = group.iter().filter(|(k, _)| k != "operator").collect();
        if parts.len() >= 3 {
            out.push(PermissionDecl {
                object_type: parts[0].1.clone(),
                object_name: unquote(&parts[1].1),
                permission: parts[2].1.clone(),
            });
        }
    }
    out
}

fn extract_query_elements(body: Node, src: &[u8]) -> Vec<QueryElement> {
    extract_dataitems_in_section(body, src, "elements")
}

/// Extract `dataitem(...)` trees from a named section (`elements` for queries,
/// `dataset` for reports).
fn extract_dataitems_in_section(body: Node, src: &[u8], section_kw: &str) -> Vec<QueryElement> {
    section_with_keyword(body, src, section_kw)
        .and_then(|s| s.child_by_field_name("body"))
        .map(|b| collect_dataitems(b, src))
        .unwrap_or_default()
}

fn collect_dataitems(parent_body: Node, src: &[u8]) -> Vec<QueryElement> {
    let mut out = Vec::new();
    let mut c = parent_body.walk();
    for child in parent_body.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let kw = child
            .child_by_field_name("keyword")
            .map(|k| text(k, src).to_ascii_lowercase())
            .unwrap_or_default();
        if kw != "dataitem" {
            continue;
        }
        out.push(extract_dataitem(child, src, 0));
    }
    out
}

fn extract_dataitem(section: Node, src: &[u8], depth: usize) -> QueryElement {
    let parts = child_of_kind(section, "parenthesized_block")
        .map(|p| paren_parts(p, src))
        .unwrap_or_default();
    let name = parts.first().map(|s| unquote(s)).unwrap_or_default();
    let related_table = parts.get(1).map(|s| unquote(s));
    let mut columns = Vec::new();
    let mut filters = Vec::new();
    let mut children = Vec::new();
    if let Some(body) = section.child_by_field_name("body") {
        let mut c = body.walk();
        for child in body.children(&mut c) {
            if child.kind() != "object_section" {
                continue;
            }
            let kw = child
                .child_by_field_name("keyword")
                .map(|k| text(k, src).to_ascii_lowercase())
                .unwrap_or_default();
            match kw.as_str() {
                "column" => columns.push(extract_column(child, src)),
                "filter" => filters.push(extract_column(child, src)),
                "dataitem" if depth + 1 < MAX_NESTING => {
                    children.push(extract_dataitem(child, src, depth + 1))
                }
                _ => {}
            }
        }
    }
    QueryElement {
        name,
        related_table,
        columns,
        filters,
        properties: section
            .child_by_field_name("body")
            .map(|b| extract_object_properties(b, src))
            .unwrap_or_default(),
        children,
    }
}

/// A `column(...)` or `filter(...)` of a dataitem.
fn extract_column(section: Node, src: &[u8]) -> QueryColumn {
    let parts = child_of_kind(section, "parenthesized_block")
        .map(|p| paren_parts(p, src))
        .unwrap_or_default();
    QueryColumn {
        name: parts.first().map(|s| unquote(s)).unwrap_or_default(),
        source: parts.get(1).map(|s| unquote(s)),
        properties: section
            .child_by_field_name("body")
            .map(|b| extract_object_properties(b, src))
            .unwrap_or_default(),
    }
}

/// Find a direct `object_section` child of `body` with the given keyword.
fn section_with_keyword<'a>(body: Node<'a>, src: &[u8], keyword: &str) -> Option<Node<'a>> {
    let mut c = body.walk();
    for child in body.children(&mut c) {
        if child.kind() == "object_section" {
            if let Some(kw) = child.child_by_field_name("keyword") {
                if text(kw, src).eq_ignore_ascii_case(keyword) {
                    return Some(child);
                }
            }
        }
    }
    None
}

/// The procedures and events of an object, in source order.
pub(crate) fn procedures(body: Node) -> Vec<Node> {
    let mut c = body.walk();
    body.children(&mut c)
        .filter(|child| {
            matches!(
                child.kind(),
                "procedure_declaration" | "event_procedure_declaration"
            )
        })
        .collect()
}

fn extract_methods(body: Node, src: &[u8]) -> Vec<MethodSymbol> {
    procedures(body)
        .into_iter()
        .map(|procedure| extract_procedure(procedure, src))
        .collect()
}

pub(crate) fn extract_procedure(node: Node, src: &[u8]) -> MethodSymbol {
    let name = node
        .child_by_field_name("name")
        .map(|n| unquote(text(n, src)))
        .unwrap_or_default();
    let parameters = node
        .child_by_field_name("parameters")
        .map(|p| extract_parameters(p, src))
        .unwrap_or_default();
    let return_type = node
        .child_by_field_name("return_type")
        .map(|t| extract_type_reference(t, src));
    let attributes = extract_attributes(node, src);
    MethodSymbol {
        name,
        parameters,
        return_type,
        attributes,
        is_local: has_modifier(node, src, "local"),
        is_internal: has_modifier(node, src, "internal"),
        is_protected: has_modifier(node, src, "protected"),
    }
}

pub(crate) fn extract_parameters(param_list: Node, src: &[u8]) -> Vec<ParameterSymbol> {
    let mut out = Vec::new();
    let mut c = param_list.walk();
    for child in param_list.children(&mut c) {
        if child.kind() != "parameter" {
            continue;
        }
        let mut is_var = false;
        let mut pc = child.walk();
        for n in child.children(&mut pc) {
            if n.kind() == "kw_var" {
                is_var = true;
            }
        }
        let name = child
            .child_by_field_name("name")
            .map(|n| text(n, src).to_string())
            .unwrap_or_default();
        let type_name = child
            .child_by_field_name("type")
            .map(|t| extract_type_reference(t, src))
            .unwrap_or_default();
        out.push(ParameterSymbol {
            name: unquote(&name),
            type_name,
            is_var,
        });
    }
    out
}

pub(crate) fn extract_attributes(proc_node: Node, src: &[u8]) -> Vec<AttributeSymbol> {
    let mut out = Vec::new();
    let mut c = proc_node.walk();
    for child in proc_node.children(&mut c) {
        if child.kind() != "attribute" {
            continue;
        }
        let name = child
            .child_by_field_name("name")
            .map(|n| text(n, src).to_string())
            .unwrap_or_else(|| {
                // Fall back to the first identifier child.
                child_of_kind(child, "identifier")
                    .map(|n| text(n, src).to_string())
                    .unwrap_or_default()
            });
        let mut arguments = Vec::new();
        let mut ac = child.walk();
        for n in child.children(&mut ac) {
            if n.kind() == "attribute_argument_list" {
                let mut lc = n.walk();
                for arg in n.children(&mut lc) {
                    if arg.kind() == "attribute_argument" {
                        arguments.push(text(arg, src).trim().to_string());
                    }
                }
            }
        }
        out.push(AttributeSymbol { name, arguments });
    }
    out
}

/// The type a `type_reference` node (or a node that wraps one) spells, in the
/// canonical text of [`TypeShape`].
fn extract_type_reference(node: Node, src: &[u8]) -> String {
    let reference = if node.kind() == "type_reference" {
        node
    } else {
        child_of_kind(node, "type_reference").unwrap_or(node)
    };
    TypeShape::parse(text(reference, src)).to_text()
}

fn extract_table_fields(body: Node, src: &[u8]) -> Vec<FieldSymbol> {
    let Some(fields_section) = find_section(body, src, "field") else {
        return Vec::new();
    };
    let Some(inner) = fields_section.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut c = inner.walk();
    for child in inner.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        if let Some(f) = extract_one_field(child, src) {
            out.push(f);
        }
    }
    out
}

fn extract_one_field(section: Node, src: &[u8]) -> Option<FieldSymbol> {
    let pblock = child_of_kind(section, "parenthesized_block")?;
    // parenthesized_block: integer ; name ; <type pieces...>
    let parts = paren_parts(pblock, src);
    let id = parts.first()?.parse::<i32>().ok()?;
    let name = unquote(parts.get(1)?);
    let type_name = field_type_from_block(pblock, src);
    let properties = section
        .child_by_field_name("body")
        .map(|b| extract_object_properties(b, src))
        .unwrap_or_default();
    Some(FieldSymbol {
        id,
        name,
        type_name,
        properties,
    })
}

/// A field's type is what follows the second `;` of `(id; name; type)`.
pub(crate) fn field_type_from_block(pblock: Node, src: &[u8]) -> String {
    let mut c = pblock.walk();
    let Some(separator) = pblock
        .children(&mut c)
        .filter(|child| child.kind() == "semicolon")
        .nth(1)
    else {
        return String::new();
    };
    let end = pblock
        .child(pblock.child_count().saturating_sub(1))
        .filter(|last| last.kind() == ")")
        .map_or(pblock.end_byte(), |last| last.start_byte());
    let spelled = std::str::from_utf8(&src[separator.end_byte()..end]).unwrap_or_default();
    TypeShape::parse(spelled).to_text()
}

/// Extract `fieldgroups { fieldgroup(Name; f1, f2) }` — same shape as keys.
fn extract_field_groups(body: Node, src: &[u8]) -> Vec<KeySymbol> {
    let Some(section) = find_section(body, src, "fieldgroup") else {
        return Vec::new();
    };
    let Some(inner) = section.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut c = inner.walk();
    for child in inner.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        let Some(pblock) = child_of_kind(child, "parenthesized_block") else {
            continue;
        };
        let parts = paren_parts(pblock, src);
        let Some(name) = parts.first() else { continue };
        out.push(KeySymbol {
            name: unquote(name),
            field_names: parts.iter().skip(1).map(|s| unquote(s)).collect(),
            properties: child
                .child_by_field_name("body")
                .map(|b| extract_object_properties(b, src))
                .unwrap_or_default(),
        });
    }
    out
}

fn extract_table_keys(body: Node, src: &[u8]) -> Vec<KeySymbol> {
    // `keys { key(Name; F1, F2) {} }` parses as a dedicated `key_section` whose
    // `body:` holds `key_declaration` nodes. The key name is the `name:` field
    // and the field references are the `fields:` `key_field_list` (interleaved
    // with `comma` nodes); key properties are the `key_declaration`'s `body:`.
    let mut sc = body.walk();
    let mut keys_section = None;
    for child in body.children(&mut sc) {
        if child.kind() == "key_section" {
            keys_section = Some(child);
            break;
        }
    }
    let Some(keys_section) = keys_section else {
        return Vec::new();
    };
    let Some(inner) = keys_section.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut c = inner.walk();
    for child in inner.children(&mut c) {
        if child.kind() != "key_declaration" {
            continue;
        }
        let Some(name) = child.child_by_field_name("name") else {
            continue;
        };
        let mut field_names = Vec::new();
        if let Some(list) = child.child_by_field_name("fields") {
            let mut fc = list.walk();
            for field in list.named_children(&mut fc) {
                if field.kind() == "comma" {
                    continue;
                }
                field_names.push(unquote(text(field, src)));
            }
        }
        let properties = child
            .child_by_field_name("body")
            .map(|b| extract_object_properties(b, src))
            .unwrap_or_default();
        out.push(KeySymbol {
            name: unquote(text(name, src)),
            field_names,
            properties,
        });
    }
    out
}

fn extract_enum_values(body: Node, src: &[u8]) -> (Vec<EnumValueSymbol>, Vec<Vec<PropertyValue>>) {
    let mut values = Vec::new();
    let mut props = Vec::new();
    let mut c = body.walk();
    for child in body.children(&mut c) {
        if child.kind() != "enum_value_declaration" {
            continue;
        }
        let ordinal = child
            .child_by_field_name("id")
            .and_then(|n| text(n, src).parse::<i32>().ok())
            .unwrap_or(0);
        let name = child
            .child_by_field_name("name")
            .map(|n| unquote(text(n, src)))
            .unwrap_or_default();
        let value_props = child
            .child_by_field_name("body")
            .or_else(|| child_of_kind(child, "object_body"))
            .map(|b| extract_object_properties(b, src))
            .unwrap_or_default();
        values.push(EnumValueSymbol {
            ordinal,
            name,
            is_obsolete: value_props.iter().any(PropertyValue::is_pending),
        });
        props.push(value_props);
    }
    (values, props)
}

fn extract_object_properties(body: Node, src: &[u8]) -> Vec<PropertyValue> {
    let mut out = Vec::new();
    let mut c = body.walk();
    for child in body.children(&mut c) {
        if child.kind() != "property_assignment" {
            continue;
        }
        let name = child
            .child_by_field_name("name")
            .map(|n| text(n, src).to_string())
            .unwrap_or_default();
        // The grammar's `value` field is `repeat1(...)`, so a list value
        // (`Scripts = 'a', 'b';`) spans several nodes — take the full source span
        // from the first value node to the last, not just the first.
        let mut vc = child.walk();
        let value_nodes: Vec<Node> = child.children_by_field_name("value", &mut vc).collect();
        let value = match (value_nodes.first(), value_nodes.last()) {
            (Some(first), Some(last)) => {
                let raw = std::str::from_utf8(&src[first.start_byte()..last.end_byte()])
                    .unwrap_or_default();
                if name.to_ascii_uppercase().ends_with("ML") && value_nodes.len() > 1 {
                    multi_language_value(&value_nodes, src)
                } else if name.eq_ignore_ascii_case("APIVersion") {
                    // alc keeps the quotes of this list.
                    raw.trim().to_string()
                } else {
                    unquote_prop_value(raw)
                }
            }
            _ => String::new(),
        };
        if !name.is_empty() {
            out.push(PropertyValue { name, value });
        }
    }
    out
}

/// `ENU = 'one', FRA = 'un', Locked = true` as alc writes it: `ENU=one;FRA=un`.
fn multi_language_value(nodes: &[Node], src: &[u8]) -> String {
    nodes
        .split(|node| node.kind() == "comma")
        .filter_map(|entry| match entry {
            [language, _, value] if value.kind() == "string" => Some((language, value)),
            _ => None,
        })
        .filter(|(language, _)| !is_text_attribute(text(**language, src)))
        .map(|(language, value)| {
            format!(
                "{}={}",
                text(*language, src),
                unquote_prop_value(text(*value, src))
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// The attributes a text property takes after its value.
fn is_text_attribute(name: &str) -> bool {
    ["Comment", "Locked", "MaxLength"]
        .iter()
        .any(|attribute| name.eq_ignore_ascii_case(attribute))
}

pub(crate) fn text<'a>(node: Node, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

/// The name an identifier stands for. Text in any other form stays as written.
pub(crate) fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t.unquote_identifier().into_owned()
    } else {
        t.to_string()
    }
}

/// Cut a property value's trailing attribute list.
///
/// `Caption = 'SEPA CT', Locked = true;` and `Caption = 'Bye %1', Comment =
/// 'wave';` are one `property_assignment` in the grammar, whose value field
/// spans the attributes too. alc records only the value (`SEPA CT`), so the
/// whole span would otherwise reach both `SymbolReference.json` and the
/// packaged XLIFF.
///
/// A list-valued property (`Scripts = 'a', 'b';`, `Permissions = tabledata X =
/// RIMD, table X = R;`, `DefaultImplementation = IA = A, IB = B;`) looks the same
/// up to the comma. What separates them is the name after it. A comma inside
/// parentheses belongs to the value, as in the filter list of a `CalcFormula`.
fn strip_property_attributes(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if byte == b'\'' || byte == b'"' => quote = Some(byte),
            None if byte == b'(' => depth += 1,
            None if byte == b')' => depth = depth.saturating_sub(1),
            None if byte == b',' && depth == 0 => {
                let rest = s[index + 1..].trim_start();
                let name_len = rest
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                if is_text_attribute(&rest[..name_len])
                    && rest[name_len..].trim_start().starts_with('=')
                {
                    return &s[..index];
                }
            }
            None => {}
        }
    }
    s
}

/// Strip a property value's surrounding quotes. A single quoted token is
/// unwrapped and each doubled quote inside it becomes one quote, so
/// `'Customer''s Name'` gives `Customer's Name`. A multi-token expression like
/// `"Sweep Hdr"."No."` (a TableRelation) keeps its quotes verbatim, because its
/// inner quote is not doubled.
fn unquote_prop_value(s: &str) -> String {
    let t = strip_property_attributes(s).trim();
    let q = t.chars().next();
    if t.len() >= 2 && (q == Some('\'') || q == Some('"')) && t.ends_with(q.unwrap()) {
        let quote = q.unwrap();
        let inner = &t[1..t.len() - 1];
        let doubled = format!("{quote}{quote}");
        if !inner.replace(&doubled, "").contains(quote) {
            return inner.replace(&doubled, &quote.to_string());
        }
    }
    t.to_string()
}

pub(crate) fn child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    // Index-based to avoid the cursor-lifetime trap when returning the Node.
    for i in 0..node.child_count() {
        if let Some(n) = node.child(i) {
            if n.kind() == kind {
                return Some(n);
            }
        }
    }
    None
}

/// The non-punctuation tokens of a `parenthesized_block`, split on `;` and `,`
/// into a flat list (e.g. `(1; "Entry No."; Integer)` → `["1", "\"Entry No.\"", ...]`).
pub(crate) fn paren_parts(pblock: Node, src: &[u8]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut c = pblock.walk();
    for child in pblock.children(&mut c) {
        match child.kind() {
            "(" | ")" | "semicolon" | "comma" => {}
            _ => parts.push(text(child, src).to_string()),
        }
    }
    parts
}

/// Find the `fields`/`keys`-style `object_section` whose inner sections use the
/// given member `keyword` (e.g. inner `field` or `key`).
fn find_section<'a>(body: Node<'a>, src: &[u8], member_keyword: &str) -> Option<Node<'a>> {
    let mut c = body.walk();
    for child in body.children(&mut c) {
        if child.kind() != "object_section" {
            continue;
        }
        // Look one level down for an inner section with the member keyword.
        if let Some(inner) = child.child_by_field_name("body") {
            let mut ic = inner.walk();
            for sub in inner.children(&mut ic) {
                if sub.kind() == "object_section" {
                    if let Some(kw) = sub.child_by_field_name("keyword") {
                        if text(kw, src).eq_ignore_ascii_case(member_keyword) {
                            return Some(child);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn property_attributes_are_cut_from_the_value() {
        assert_eq!(
            strip_property_attributes("'SEPA CT', Locked = true"),
            "'SEPA CT'"
        );
        assert_eq!(
            strip_property_attributes("'Bye %1',Comment='wave'"),
            "'Bye %1'"
        );
        // A list value has no `Name =` after the comma, so it is kept whole.
        assert_eq!(
            strip_property_attributes("'a.js', 'b.js'"),
            "'a.js', 'b.js'"
        );
        assert_eq!(
            strip_property_attributes("tabledata Widget = RIMD, table Widget = X"),
            "tabledata Widget = RIMD, table Widget = X"
        );
        // A comma inside the literal is not a separator.
        assert_eq!(
            strip_property_attributes("'Hello, world', Locked = true"),
            "'Hello, world'"
        );
    }

    #[test]
    fn doubled_apostrophe_caption_is_unescaped() {
        let objects = extract_objects(
            "table 50100 Widget { fields { field(2; Name; Text[100]) \
             { Caption = 'Customer''s Name'; } } }",
            "src/Widget.al",
        );
        let field = &objects[0].entry.fields[0];
        let caption = field
            .properties
            .iter()
            .find(|property| property.name.eq_ignore_ascii_case("Caption"))
            .expect("field caption");
        assert_eq!(caption.value, "Customer's Name");
        assert_eq!(
            unquote_prop_value("\"Sweep Hdr\".\"No.\""),
            "\"Sweep Hdr\".\"No.\""
        );
    }

    #[test]
    fn locked_caption_keeps_only_the_caption_text() {
        // alc 17.0.34.45391 records `Caption` as `SEPA CT` for this
        // declaration; the whole `'SEPA CT', Locked = true` span used to reach
        // both SymbolReference.json and the packaged XLIFF.
        let objects = extract_objects(
            "table 50100 Widget { fields { field(2; Name; Text[100]) \
             { Caption = 'SEPA CT', Locked = true; } } }",
            "src/Widget.al",
        );
        let field = &objects[0].entry.fields[0];
        let caption = field
            .properties
            .iter()
            .find(|property| property.name.eq_ignore_ascii_case("Caption"))
            .expect("field caption");
        assert_eq!(caption.value, "SEPA CT");
    }
}
