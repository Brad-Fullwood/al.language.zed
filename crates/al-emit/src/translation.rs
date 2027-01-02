//! The translatable texts of an object and the XLIFF files built from them.
//!
//! alc writes two kinds of file. `Translations/<app>.g.xlf` lists every label
//! and label property for translators. `TextData/<app>.TextData.<culture>.xliff`
//! holds the texts Business Central shows for tables, pages and reports. Both
//! walk the same members, so `extract` records them once as a tree.

use std::collections::{BTreeMap, HashMap};

use al_symbols::model::ObjectKind;
use al_syntax::IdentifierText;
use tree_sitter::Node;

use super::manifest::{xml_escape_attr, xml_escape_text};
use super::symbol_extract::{
    child_of_kind, declared_names, is_change_keyword, is_move_keyword, paren_parts, text, unquote,
    EmitObject, MAX_NESTING,
};
use super::symbol_reference::{self, Resolver};

/// The members that own texts, with alc's `SymbolKind` number. alc orders
/// members by this number, then by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemberKind {
    Object = 0,
    Label = 40,
    Method = 41,
    Field = 50,
    FieldGroup = 57,
    Control = 60,
    Action = 61,
    EnumValue = 62,
    View = 63,
    Change = 80,
    QueryDataItem = 100,
    QueryFilter = 101,
    QueryColumn = 102,
    ReportDataItem = 103,
    ReportColumn = 104,
    ReportLabel = 105,
    RequestPage = 106,
    XmlPortNode = 109,
    RequestPageExtension = 115,
    ReportLayout = 116,
}

impl MemberKind {
    /// The word that stands for this kind in a trans-unit id.
    fn id_word(self) -> &'static str {
        match self {
            MemberKind::Object => "",
            MemberKind::Label => "NamedType",
            MemberKind::Method => "Method",
            MemberKind::Field => "Field",
            MemberKind::FieldGroup => "FieldGroup",
            MemberKind::Control => "Control",
            MemberKind::Action => "Action",
            MemberKind::EnumValue => "EnumValue",
            MemberKind::View => "View",
            MemberKind::Change => "Change",
            MemberKind::QueryDataItem => "QueryDataItem",
            MemberKind::QueryFilter => "QueryFilter",
            MemberKind::QueryColumn => "QueryColumn",
            MemberKind::ReportDataItem => "ReportDataItem",
            MemberKind::ReportColumn => "ReportColumn",
            MemberKind::ReportLabel => "ReportLabel",
            MemberKind::RequestPage => "RequestPage",
            MemberKind::XmlPortNode => "XmlPortNode",
            MemberKind::RequestPageExtension => "RequestPageExtension",
            MemberKind::ReportLayout => "ReportLayout",
        }
    }
}

/// A label value: `'text', Comment = '...', MaxLength = n, Locked = true`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelText {
    pub text: String,
    pub comment: String,
    pub max_length: Option<u32>,
    pub locked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyText {
    Label(LabelText),
    /// A `...ML` property: language code and text, in source order.
    Languages(Vec<(String, String)>),
}

/// One member and the texts it owns.
#[derive(Debug, Clone)]
pub struct TextNode {
    pub kind: MemberKind,
    pub name: String,
    /// The name alc orders this member by, when it differs from `name`.
    sort_name: Option<String>,
    pub properties: Vec<(&'static str, PropertyText)>,
    /// The text of a label variable or a report label.
    pub label: Option<LabelText>,
    pub children: Vec<TextNode>,
    caption_candidate: bool,
    option_members: Option<String>,
    removed: bool,
    moved: bool,
}

impl TextNode {
    fn new(kind: MemberKind, name: String) -> Self {
        TextNode {
            kind,
            name,
            sort_name: None,
            properties: Vec::new(),
            label: None,
            children: Vec::new(),
            caption_candidate: false,
            option_members: None,
            removed: false,
            moved: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.properties.is_empty() && self.label.is_none() && self.children.is_empty()
    }

    fn has_property(&self, property: &str) -> bool {
        self.properties.iter().any(|(name, _)| *name == property)
    }
}

/// A `[Caption('...')]` on a procedure that a web service can expose.
#[derive(Debug, Clone)]
pub struct ProcedureCaption {
    /// Position of the procedure in `SymbolEntry::methods`.
    pub method: usize,
    pub label: LabelText,
}

/// Everything translatable in one object.
#[derive(Debug, Clone)]
pub struct ObjectTexts {
    pub root: TextNode,
    pub procedures: Vec<ProcedureCaption>,
}

impl Default for ObjectTexts {
    fn default() -> Self {
        ObjectTexts {
            root: TextNode::new(MemberKind::Object, String::new()),
            procedures: Vec::new(),
        }
    }
}

const TRANSLATABLE: &[&str] = &[
    "Caption",
    "OptionCaption",
    "InstructionalText",
    "PromotedActionCategories",
    "AdditionalSearchTerms",
    "EntityCaption",
    "EntitySetCaption",
    "ToolTip",
    "AboutText",
    "AboutTitle",
    "RequestFilterHeading",
    "Summary",
    "ProfileDescription",
];

/// What the sections around a member say about its kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Object(ObjectKind),
    RequestPage,
    Fields,
    FieldGroups,
    Layout,
    Actions,
    Views,
    Dataset,
    Elements,
    Schema,
    Rendering,
    Labels,
}

/// Read the texts of the object whose `object_body` is `body`.
pub(crate) fn extract(body: Node, src: &[u8], kind: ObjectKind, name: &str) -> ObjectTexts {
    let mut root = TextNode::new(MemberKind::Object, name.to_string());
    root.caption_candidate = matches!(
        kind,
        ObjectKind::Table
            | ObjectKind::Page
            | ObjectKind::Report
            | ObjectKind::Query
            | ObjectKind::XmlPort
    );
    let mut procedures = Vec::new();
    read_body(body, src, Section::Object(kind), kind, &mut root, 0);
    for (method, declaration) in super::symbol_extract::procedures(body)
        .into_iter()
        .enumerate()
    {
        if let Some(label) = procedure_caption(declaration, src) {
            procedures.push(ProcedureCaption { method, label });
        }
    }
    ObjectTexts { root, procedures }
}

fn read_body(
    body: Node,
    src: &[u8],
    section: Section,
    object: ObjectKind,
    owner: &mut TextNode,
    depth: usize,
) {
    if depth >= MAX_NESTING {
        return;
    }
    let mut changes = 0;
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        match child.kind() {
            "property_assignment" if section == Section::Labels => {
                let Some(name) = child.child_by_field_name("name") else {
                    continue;
                };
                let mut node = TextNode::new(MemberKind::ReportLabel, unquote(text(name, src)));
                node.label = match property_text(child, src) {
                    PropertyText::Label(label) => Some(label),
                    // alc takes the English text of a multilanguage label, or
                    // the first one.
                    PropertyText::Languages(texts) => texts
                        .iter()
                        .find(|(code, _)| culture_of(code) == Some("en-US"))
                        .or(texts.first())
                        .map(|(_, text)| LabelText {
                            text: text.clone(),
                            ..Default::default()
                        }),
                };
                owner.children.push(node);
            }
            "property_assignment" => read_property(child, src, owner),
            "object_var_section" | "var_section" => read_labels(child, src, owner),
            "procedure_declaration" | "event_procedure_declaration" | "trigger_declaration" => {
                let Some(name) = child.child_by_field_name("name") else {
                    continue;
                };
                let mut method = TextNode::new(MemberKind::Method, unquote(text(name, src)));
                let mut parts = child.walk();
                for part in child.children(&mut parts) {
                    if part.kind() == "var_section" {
                        read_labels(part, src, &mut method);
                    }
                }
                push(owner, method);
            }
            "enum_value_declaration" => {
                let name = child
                    .child_by_field_name("name")
                    .map(|name| unquote(text(name, src)))
                    .unwrap_or_default();
                let mut value = TextNode::new(MemberKind::EnumValue, name);
                if let Some(inner) = child
                    .child_by_field_name("body")
                    .or_else(|| child_of_kind(child, "object_body"))
                {
                    read_body(inner, src, section, object, &mut value, depth + 1);
                }
                push(owner, value);
            }
            "object_section" => {
                read_section(child, src, section, object, owner, &mut changes, depth);
            }
            _ => {}
        }
    }
}

fn read_section(
    node: Node,
    src: &[u8],
    section: Section,
    object: ObjectKind,
    owner: &mut TextNode,
    changes: &mut usize,
    depth: usize,
) {
    let keyword = node
        .child_by_field_name("keyword")
        .map(|keyword| text(keyword, src).to_ascii_lowercase())
        .unwrap_or_default();
    let body = node.child_by_field_name("body");
    let names = child_of_kind(node, "parenthesized_block")
        .map(|block| paren_parts(block, src))
        .unwrap_or_default();
    let name = |index: usize| {
        names
            .get(index)
            .map(|name| unquote(name))
            .unwrap_or_default()
    };
    let is_extension = matches!(
        object,
        ObjectKind::PageExtension
            | ObjectKind::PageCustomization
            | ObjectKind::ReportExtension
            | ObjectKind::TableExtension
    );

    let inner = match (section, keyword.as_str()) {
        (Section::Object(_), "fields") => Some(Section::Fields),
        (Section::Object(_), "fieldgroups") => Some(Section::FieldGroups),
        (Section::Object(_) | Section::RequestPage, "layout") => Some(Section::Layout),
        // A cue group holds its own `actions` block.
        (Section::Object(_) | Section::RequestPage | Section::Layout, "actions") => {
            Some(Section::Actions)
        }
        (Section::Object(_), "views") => Some(Section::Views),
        (Section::Object(_), "dataset") => Some(Section::Dataset),
        (Section::Object(_), "elements") => Some(Section::Elements),
        (Section::Object(_), "schema") => Some(Section::Schema),
        (Section::Object(_), "rendering") => Some(Section::Rendering),
        (Section::Object(_), "labels") => Some(Section::Labels),
        _ => None,
    };
    if let Some(inner) = inner {
        if let Some(body) = body {
            read_body(body, src, inner, object, owner, depth + 1);
        }
        return;
    }

    let mut inner = section;
    let mut member = if is_extension
        && (is_change_keyword(&keyword) || is_move_keyword(&keyword))
        && section != Section::FieldGroups
    {
        let index = *changes;
        *changes += 1;
        if is_move_keyword(&keyword) {
            return;
        }
        let mut change = TextNode::new(MemberKind::Change, name(0));
        if keyword != "modify" {
            let prefix = match section {
                Section::Actions => "ActionAdd",
                Section::Views => "ViewAdd",
                Section::Dataset if keyword == "add" => "ReportColumnAdd",
                Section::Dataset => "DataItemAdd",
                _ => "ControlAdd",
            };
            change.sort_name = Some(format!("{prefix}{index}"));
        }
        change
    } else {
        let (kind, name) = match (section, keyword.as_str()) {
            (Section::Object(_), "requestpage") => {
                inner = Section::RequestPage;
                let kind = if object == ObjectKind::ReportExtension {
                    MemberKind::RequestPageExtension
                } else {
                    MemberKind::RequestPage
                };
                (kind, "RequestOptionsPage".to_string())
            }
            (Section::Fields, "field") => (MemberKind::Field, name(1)),
            (Section::FieldGroups, "fieldgroup") => (MemberKind::FieldGroup, name(0)),
            (Section::Layout, _) => (MemberKind::Control, name(0)),
            (Section::Actions, _) => (MemberKind::Action, name(0)),
            (Section::Views, "view") => (MemberKind::View, name(0)),
            (Section::Dataset, "dataitem") => (MemberKind::ReportDataItem, name(0)),
            (Section::Dataset, "column") => (MemberKind::ReportColumn, name(0)),
            (Section::Elements, "dataitem") => (MemberKind::QueryDataItem, name(0)),
            (Section::Elements, "column") => (MemberKind::QueryColumn, name(0)),
            (Section::Elements, "filter") => (MemberKind::QueryFilter, name(0)),
            (Section::Schema, _) => (MemberKind::XmlPortNode, name(0)),
            (Section::Rendering, "layout") => (MemberKind::ReportLayout, name(0)),
            _ => return,
        };
        TextNode::new(kind, name)
    };
    if let Some(body) = body {
        read_body(body, src, inner, object, &mut member, depth + 1);
    }
    // Action areas and separators share MemberKind::Action but have no implicit caption.
    member.caption_candidate =
        section == Section::Actions && matches!(keyword.as_str(), "action" | "group");
    push(owner, member);
}

/// Add `member` when it has texts. Keep implicit caption candidates even without explicit texts.
fn push(owner: &mut TextNode, member: TextNode) {
    if member.kind == MemberKind::Field || member.caption_candidate || !member.is_empty() {
        owner.children.push(member);
    }
}

fn read_property(assignment: Node, src: &[u8], owner: &mut TextNode) {
    let Some(name) = assignment
        .child_by_field_name("name")
        .map(|name| text(name, src))
    else {
        return;
    };
    if owner.kind == MemberKind::Field && name.eq_ignore_ascii_case("OptionMembers") {
        // A list spans multiple value nodes. Reuse the AL type parser for quoted and empty members.
        let mut cursor = assignment.walk();
        let mut values = assignment.children_by_field_name("value", &mut cursor);
        if let Some(first) = values.next() {
            let last = values.last().unwrap_or(first);
            let raw =
                std::str::from_utf8(&src[first.start_byte()..last.end_byte()]).unwrap_or_default();
            owner.option_members = Some(
                super::type_text::TypeShape::parse(&format!("Option {raw}"))
                    .option_members
                    .join(","),
            );
        }
        return;
    }
    if name.eq_ignore_ascii_case("ObsoleteState") {
        let state = assignment
            .child_by_field_name("value")
            .map(|value| text(value, src))
            .unwrap_or_default();
        owner.removed = state.eq_ignore_ascii_case("Removed");
        owner.moved = state.eq_ignore_ascii_case("Moved");
        return;
    }
    let is = |known: &&&str| {
        name.eq_ignore_ascii_case(known)
            || (name.len() == known.len() + 2
                && name.is_char_boundary(known.len())
                && name[..known.len()].eq_ignore_ascii_case(known)
                && name[known.len()..].eq_ignore_ascii_case("ML"))
    };
    if let Some(property) = TRANSLATABLE.iter().find(is) {
        owner
            .properties
            .push((property, property_text(assignment, src)));
    }
}

/// Read the value of a label property or report label.
fn property_text(assignment: Node, src: &[u8]) -> PropertyText {
    let mut cursor = assignment.walk();
    let values: Vec<Node> = assignment
        .children_by_field_name("value", &mut cursor)
        .collect();
    let mut label = LabelText::default();
    let mut languages = Vec::new();
    for (index, part) in values
        .split(|value| value.kind() == "comma" || text(*value, src) == ",")
        .enumerate()
    {
        match part {
            [value] if index == 0 => label.text = string_value(text(*value, src)),
            [name, _, value] => {
                let (name, value) = (text(*name, src), text(*value, src));
                if !set_label_attribute(&mut label, name, value) {
                    languages.push((name.to_string(), string_value(value)));
                }
            }
            _ => {}
        }
    }
    if languages.is_empty() {
        PropertyText::Label(label)
    } else {
        PropertyText::Languages(languages)
    }
}

/// Apply `Comment`, `MaxLength` or `Locked`. Returns whether `name` is one.
fn set_label_attribute(label: &mut LabelText, name: &str, value: &str) -> bool {
    if name.eq_ignore_ascii_case("Comment") {
        label.comment = string_value(value);
    } else if name.eq_ignore_ascii_case("MaxLength") {
        label.max_length = value.trim().parse().ok();
    } else if name.eq_ignore_ascii_case("Locked") {
        label.locked = value.trim().eq_ignore_ascii_case("true");
    } else {
        return false;
    }
    true
}

/// The text of an AL string literal.
fn string_value(literal: &str) -> String {
    let literal = literal.trim();
    literal
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .map_or_else(|| literal.to_string(), |inner| inner.replace("''", "'"))
}

/// Add each label variable of a `var` section to `owner`.
fn read_labels(section: Node, src: &[u8], owner: &mut TextNode) {
    let mut cursor = section.walk();
    for variable in section.children(&mut cursor) {
        let Some(declaration) = child_of_kind(variable, "label_declaration") else {
            continue;
        };
        let mut label = LabelText {
            text: declaration
                .child_by_field_name("value")
                .map(|value| string_value(text(value, src)))
                .unwrap_or_default(),
            ..Default::default()
        };
        let mut parts = declaration.walk();
        for property in declaration.children(&mut parts) {
            if property.kind() != "label_property" {
                continue;
            }
            if let (Some(name), Some(value)) = (
                property.child_by_field_name("name"),
                property.child_by_field_name("value"),
            ) {
                set_label_attribute(&mut label, text(name, src), text(value, src));
            }
        }
        for name in declared_names(declaration, src) {
            let mut node = TextNode::new(MemberKind::Label, name);
            node.label = Some(label.clone());
            owner.children.push(node);
        }
    }
}

fn procedure_caption(declaration: Node, src: &[u8]) -> Option<LabelText> {
    let attributes = super::symbol_extract::extract_attributes(declaration, src);
    let caption = attributes
        .iter()
        .find(|attribute| attribute.name.eq_ignore_ascii_case("Caption"))?;
    let argument = |index: usize| caption.arguments.get(index).map(String::as_str);
    Some(LabelText {
        text: string_value(argument(0)?),
        locked: argument(1).is_some_and(|value| value.eq_ignore_ascii_case("true")),
        comment: argument(2).map(string_value).unwrap_or_default(),
        max_length: argument(3).and_then(|value| value.parse().ok()),
    })
}

/// The .NET culture of a `...ML` language code. Business Central uses the
/// Windows three-letter codes. Returns `None` for a code not listed here.
pub fn culture_of(code: &str) -> Option<&'static str> {
    const CULTURES: &[(&str, &str)] = &[
        ("ARA", "ar-SA"),
        ("BGR", "bg-BG"),
        ("CHS", "zh-CN"),
        ("CHT", "zh-TW"),
        ("CSY", "cs-CZ"),
        ("DAN", "da-DK"),
        ("DEA", "de-AT"),
        ("DES", "de-CH"),
        ("DEU", "de-DE"),
        ("ELL", "el-GR"),
        ("ENA", "en-AU"),
        ("ENC", "en-CA"),
        ("ENG", "en-GB"),
        ("ENI", "en-IE"),
        ("ENU", "en-US"),
        ("ENZ", "en-NZ"),
        ("ESM", "es-MX"),
        ("ESN", "es-ES"),
        ("ESP", "es-ES_tradnl"),
        ("ETI", "et-EE"),
        ("FIN", "fi-FI"),
        ("FRA", "fr-FR"),
        ("FRB", "fr-BE"),
        ("FRC", "fr-CA"),
        ("FRS", "fr-CH"),
        ("HEB", "he-IL"),
        ("HRV", "hr-HR"),
        ("HUN", "hu-HU"),
        ("IND", "id-ID"),
        ("ISL", "is-IS"),
        ("ITA", "it-IT"),
        ("ITS", "it-CH"),
        ("JPN", "ja-JP"),
        ("KOR", "ko-KR"),
        ("LTH", "lt-LT"),
        ("LVI", "lv-LV"),
        ("MSL", "ms-MY"),
        ("NLB", "nl-BE"),
        ("NLD", "nl-NL"),
        ("NON", "nn-NO"),
        ("NOR", "nb-NO"),
        ("PLK", "pl-PL"),
        ("PTB", "pt-BR"),
        ("PTG", "pt-PT"),
        ("ROM", "ro-RO"),
        ("RUS", "ru-RU"),
        ("SKY", "sk-SK"),
        ("SLV", "sl-SI"),
        ("SVE", "sv-SE"),
        ("THA", "th-TH"),
        ("TRK", "tr-TR"),
        ("UKR", "uk-UA"),
        ("VIT", "vi-VN"),
    ];
    CULTURES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(code))
        .map(|(_, culture)| *culture)
}

/// The app name as the first part of a translation file's name.
pub fn file_stem(app_name: &str) -> String {
    let stem: String = app_name
        .chars()
        .filter(|c| !c.is_control() && !"\"<>|:*?\\/".contains(*c))
        .collect();
    if stem.is_empty() {
        "default".to_string()
    } else {
        stem
    }
}

/// The trans-unit id segment hash: `(long)FNV(name) + int.MaxValue`
/// (`LanguageFileUtilities.GetNameHash`).
pub(crate) fn name_hash(name: &str) -> i64 {
    super::method_id::fnv1_hash(name) as i64 + 2_147_483_647
}

/// The sort key of a trans-unit id, shared by the `.app` build and
/// `xlf generate`: the id with ASCII letters upper-cased, for a stable sort
/// that ignores case. The `TextData` XLIFF in the `.app` follows this order,
/// as alc's does. The `.g.xlf` in the `.app` follows alc's walk over the
/// objects instead, which this key does not reproduce for `xlf generate`
/// (**Unit order** in `Docs/features/xliff-translation.md`).
pub fn trans_unit_order_key(id: &str) -> String {
    id.to_ascii_uppercase()
}

/// One `<trans-unit>`.
struct TransUnit {
    id: String,
    note: String,
    object_target: Option<String>,
    source: String,
    target: Option<String>,
    comment: String,
    max_length: Option<u32>,
    locked: bool,
}

/// An extension's base object: its kind, or `None` for an object of its own.
fn base_kind(kind: ObjectKind) -> Option<ObjectKind> {
    match kind {
        ObjectKind::TableExtension => Some(ObjectKind::Table),
        ObjectKind::PageExtension | ObjectKind::PageCustomization => Some(ObjectKind::Page),
        ObjectKind::ReportExtension => Some(ObjectKind::Report),
        ObjectKind::EnumExtension => Some(ObjectKind::Enum),
        ObjectKind::PermissionSetExtension => Some(ObjectKind::PermissionSet),
        ObjectKind::ProfileExtension => Some(ObjectKind::Profile),
        _ => None,
    }
}

/// How the ids of one object start, and which object they name as the target.
struct ObjectIds<'a> {
    object: &'a EmitObject,
    /// `{kind} {hash}` of the object the ids are written for.
    root: String,
    /// `{kind} {hash}` of the base object, for an extension.
    target: Option<String>,
    /// `{kind} {hash}` of the object itself, for an extension.
    label_target: Option<String>,
}

impl ObjectIds<'_> {
    /// The trans-unit for `path` below the object.
    fn unit(&self, path: &[(&str, &str)], label: &LabelText, forced_lock: bool) -> TransUnit {
        let mut id = self.root.clone();
        let mut note = format!("{} {}", self.object.entry.kind, self.object.entry.name);
        for (kind, name) in path {
            id.push_str(&format!(" - {kind} {}", name_hash(name)));
            note.push_str(&format!(" - {kind} {name}"));
        }
        let is_label = path.last().is_some_and(|(kind, _)| *kind == "NamedType");
        TransUnit {
            id,
            note,
            object_target: if is_label {
                self.label_target.clone()
            } else {
                self.target.clone()
            },
            source: label.text.clone(),
            target: None,
            comment: label.comment.clone(),
            max_length: label.max_length,
            locked: label.locked || forced_lock,
        }
    }
}

fn hashed(kind: ObjectKind, name: &str) -> String {
    format!("{kind} {}", name_hash(name))
}

/// Work out the id root of every object. alc writes the ids of an extension
/// for its base object when the base is in the same app. For a base in another
/// app it uses the extension with the lowest id among the extensions of that
/// base. A page customization keeps its own ids.
fn object_ids<'a>(objects: &'a [EmitObject], resolver: &Resolver) -> Vec<ObjectIds<'a>> {
    let base = |object: &EmitObject| {
        let kind = base_kind(object.entry.kind)?;
        let spelled = object.entry.extends.as_deref()?;
        let found = symbol_reference::lookup(resolver, kind, spelled);
        let name = match found {
            Some(found) if !found.name.is_empty() => found.name.clone(),
            _ => spelled.unquote_identifier().into_owned(),
        };
        let in_this_app = found.is_some_and(|found| found.module_id.is_none());
        Some((kind, name, in_this_app))
    };
    let mut lowest: HashMap<(ObjectKind, String), &EmitObject> = HashMap::new();
    for object in objects {
        if object.entry.kind == ObjectKind::PageCustomization {
            continue;
        }
        if let Some((kind, name, _)) = base(object) {
            lowest
                .entry((kind, name.to_lowercase()))
                .and_modify(|current| {
                    if object.entry.id < current.entry.id {
                        *current = object;
                    }
                })
                .or_insert(object);
        }
    }
    objects
        .iter()
        .map(|object| {
            let own = hashed(object.entry.kind, &object.entry.name);
            let Some((kind, name, in_this_app)) = base(object) else {
                return ObjectIds {
                    object,
                    root: own,
                    target: None,
                    label_target: None,
                };
            };
            let target = hashed(kind, &name);
            let root = if object.entry.kind == ObjectKind::PageCustomization {
                own.clone()
            } else if in_this_app {
                target.clone()
            } else {
                lowest
                    .get(&(kind, name.to_lowercase()))
                    .map_or_else(|| own.clone(), |o| hashed(o.entry.kind, &o.entry.name))
            };
            ObjectIds {
                object,
                root,
                target: Some(target),
                label_target: Some(own),
            }
        })
        .collect()
}

/// Members in the order alc visits them.
fn ordered(children: &[TextNode]) -> Vec<&TextNode> {
    let mut sorted: Vec<&TextNode> = children.iter().collect();
    sorted.sort_by_cached_key(|node| {
        let name = node.sort_name.as_deref().unwrap_or(&node.name);
        (node.kind, name.to_uppercase())
    });
    sorted
}

/// The path of a member below its object. Only a method or a label variable
/// keeps the member it stands in, so a control's path does not name the groups
/// around it.
fn member_path<'a>(parent: Option<&'a TextNode>, node: &'a TextNode) -> Vec<(&'a str, &'a str)> {
    let mut path = Vec::new();
    if node.kind == MemberKind::Object {
        return path;
    }
    if matches!(node.kind, MemberKind::Method | MemberKind::Label) {
        if let Some(parent) = parent.filter(|parent| parent.kind != MemberKind::Object) {
            path.push((parent.kind.id_word(), parent.name.as_str()));
        }
    }
    path.push((node.kind.id_word(), node.name.as_str()));
    path
}

/// Order objects as alc does: the namespaces inside a namespace by name, then
/// its objects by kind and name.
fn walk_order(object: &EmitObject) -> (Vec<(u8, String)>, u8, String) {
    let mut namespace: Vec<(u8, String)> = object
        .entry
        .namespace
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(|segment| (0, segment.to_uppercase()))
        .collect();
    namespace.push((1, String::new()));
    let kind = match object.entry.kind {
        ObjectKind::Table => 10,
        ObjectKind::Codeunit => 11,
        ObjectKind::Page => 12,
        ObjectKind::Report => 13,
        ObjectKind::Query => 14,
        ObjectKind::XmlPort => 15,
        ObjectKind::PageExtension => 16,
        ObjectKind::TableExtension => 17,
        ObjectKind::Profile => 18,
        ObjectKind::ControlAddIn => 19,
        ObjectKind::PageCustomization => 21,
        ObjectKind::Enum => 22,
        ObjectKind::EnumExtension => 23,
        ObjectKind::ProfileExtension => 24,
        ObjectKind::Interface => 25,
        ObjectKind::PermissionSet => 26,
        ObjectKind::ReportExtension => 27,
        ObjectKind::PermissionSetExtension => 28,
        _ => 29,
    };
    (namespace, kind, object.entry.name.to_uppercase())
}

/// The generated translation file (`Translations/<app>.g.xlf`) that the
/// `TranslationFile` feature asks for. `locked` adds the locked texts, as the
/// `GenerateLockedTranslations` feature does.
pub fn generated_translation_xlf(
    objects: &[EmitObject],
    external: &symbol_reference::ExternalSymbols,
    app_name: &str,
    locked: bool,
) -> Vec<u8> {
    generated_translation_with_captions(objects, external, app_name, locked, false)
}

pub(crate) fn generated_translation_with_captions(
    objects: &[EmitObject],
    external: &symbol_reference::ExternalSymbols,
    app_name: &str,
    locked: bool,
    generate_captions: bool,
) -> Vec<u8> {
    let resolver = symbol_reference::merged_resolver(objects, &external.resolver);
    let mut ids = object_ids(objects, &resolver);
    ids.sort_by_cached_key(|ids| walk_order(ids.object));
    let mut units = Vec::new();
    for ids in &ids {
        let root = &ids.object.texts.root;
        generated_units(ids, None, root, generate_captions, &resolver, &mut units);
    }
    units.retain(|unit| locked || !unit.locked);
    xliff_document(app_name, "en-US", &units)
}

fn generated_units(
    ids: &ObjectIds<'_>,
    parent: Option<&TextNode>,
    node: &TextNode,
    generate_captions: bool,
    resolver: &Resolver,
    out: &mut Vec<TransUnit>,
) {
    if node.moved {
        return;
    }
    let path = member_path(parent, node);
    if let Some(label) = &node.label {
        out.push(ids.unit(&path, label, false));
        return;
    }
    let forced_lock =
        node.removed || (node.kind == MemberKind::Field && ids.object.texts.root.removed);
    let mut units: Vec<TransUnit> = node
        .properties
        .iter()
        .filter_map(|(property, text)| match text {
            PropertyText::Label(label) => {
                let mut path = path.clone();
                path.push(("Property", property));
                Some(ids.unit(&path, label, forced_lock))
            }
            PropertyText::Languages(_) => None,
        })
        .collect();
    let mut implicit = |property: &'static str, text: &str| {
        let mut path = path.clone();
        path.push(("Property", property));
        let label = LabelText {
            text: text.to_string(),
            ..Default::default()
        };
        units.push(ids.unit(&path, &label, forced_lock));
    };
    if (node.kind == MemberKind::Field || (generate_captions && node.caption_candidate))
        && !node.has_property("Caption")
    {
        implicit("Caption", &node.name);
    }
    if generate_captions && !node.has_property("OptionCaption") {
        if let Some(members) = &node.option_members {
            implicit("OptionCaption", members);
        }
    }
    units.sort_by_cached_key(|unit| trans_unit_order_key(&unit.id));
    out.append(&mut units);
    if node.kind == MemberKind::Object {
        out.extend(procedure_units(ids, resolver));
    }
    if node.kind == MemberKind::Method {
        // Locals keep their order in the source, and their path keeps the
        // member the method stands in.
        for local in &node.children {
            let mut path = path.clone();
            path.push((local.kind.id_word(), local.name.as_str()));
            if let Some(label) = &local.label {
                out.push(ids.unit(&path, label, false));
            }
        }
        return;
    }
    for child in ordered(&node.children) {
        generated_units(ids, Some(node), child, generate_captions, resolver, out);
    }
}

/// The units of the captioned procedures a web service can call: those of an
/// API page, an API query or a normal codeunit, and any with
/// `[ServiceEnabled]`.
fn procedure_units(ids: &ObjectIds<'_>, resolver: &Resolver) -> Vec<TransUnit> {
    let entry = &ids.object.entry;
    let has_value = |property: &str, value: &str| {
        entry.properties.iter().any(|found| {
            found.name.eq_ignore_ascii_case(property) && found.value.eq_ignore_ascii_case(value)
        })
    };
    let is_service = match entry.kind {
        ObjectKind::Page => has_value("PageType", "API"),
        ObjectKind::Query => has_value("QueryType", "API"),
        ObjectKind::Codeunit => {
            has_value("Subtype", "Normal")
                || !entry
                    .properties
                    .iter()
                    .any(|found| found.name.eq_ignore_ascii_case("Subtype"))
        }
        _ => false,
    };
    ids.object
        .texts
        .procedures
        .iter()
        .filter_map(|caption| {
            let method = entry.methods.get(caption.method)?;
            let has_attribute = |name: &str| {
                method
                    .attributes
                    .iter()
                    .any(|attribute| attribute.name.eq_ignore_ascii_case(name))
            };
            let hidden = method.is_local
                || ids.object.internal_methods.get(caption.method) == Some(&true)
                || symbol_reference::is_event_publisher(method);
            if hidden || !(is_service || has_attribute("ServiceEnabled")) {
                return None;
            }
            let id = symbol_reference::method_id_for(method, entry.id, resolver);
            Some(TransUnit {
                id: format!(
                    "{} - Method {}",
                    hashed(entry.kind, &entry.name),
                    name_hash(&id.to_string())
                ),
                note: format!("{} {} - Method {}", entry.kind, entry.name, method.name),
                object_target: ids.target.clone(),
                source: caption.label.text.clone(),
                target: None,
                comment: caption.label.comment.clone(),
                max_length: caption.label.max_length,
                locked: caption.label.locked,
            })
        })
        .collect()
}

/// The texts Business Central shows for tables, pages and reports, one
/// document per culture in culture order. `...ML` properties give one text for
/// each of their languages, every other label property is English.
///
/// Tables and their fields count from any runtime, pages and their members from
/// runtime 14, reports and request pages from runtime 15. Below these, and for
/// a changed member, only tooltips count.
pub fn text_data_xliffs(
    objects: &[EmitObject],
    external_resolver: &Resolver,
    runtime_major: u32,
) -> Vec<(&'static str, Vec<u8>)> {
    let resolver = symbol_reference::merged_resolver(objects, external_resolver);
    let mut ids = object_ids(objects, &resolver);
    ids.sort_by_cached_key(|ids| walk_order(ids.object));
    let mut cultures: BTreeMap<&'static str, Vec<TransUnit>> = BTreeMap::new();
    for ids in &ids {
        text_data_units(ids, &ids.object.texts.root, runtime_major, &mut cultures);
    }
    cultures
        .into_iter()
        .map(|(culture, mut units)| {
            units.sort_by_cached_key(|unit| trans_unit_order_key(&unit.id));
            (culture, xliff_document("TextDataApp", culture, &units))
        })
        .collect()
}

fn text_data_units(
    ids: &ObjectIds<'_>,
    node: &TextNode,
    runtime: u32,
    out: &mut BTreeMap<&'static str, Vec<TransUnit>>,
) {
    let object = ids.object.entry.kind;
    let in_table = matches!(object, ObjectKind::Table | ObjectKind::TableExtension);
    let visited = match node.kind {
        MemberKind::Object => {
            in_table
                || (matches!(object, ObjectKind::Page | ObjectKind::PageExtension) && runtime >= 14)
                || (object == ObjectKind::Report && runtime >= 15)
        }
        MemberKind::Field => true,
        MemberKind::Change => object == ObjectKind::TableExtension || runtime >= 14,
        MemberKind::FieldGroup | MemberKind::Control | MemberKind::Action => runtime >= 14,
        MemberKind::RequestPage => runtime >= 15,
        _ => false,
    };
    if node.moved || !visited {
        return;
    }
    let every_text = node.kind != MemberKind::Change && runtime >= 14;
    for (property, value) in &node.properties {
        if !every_text && *property != "ToolTip" {
            continue;
        }
        let mut path = member_path(None, node);
        path.push(("Property", property));
        let mut add = |culture: &'static str, text: &str| {
            let mut unit = ids.unit(&path, &LabelText::default(), false);
            unit.source = text.to_string();
            unit.target = Some(text.to_string());
            out.entry(culture).or_default().push(unit);
        };
        match value {
            PropertyText::Label(label) => add("en-US", &label.text),
            PropertyText::Languages(texts) => {
                for (code, text) in texts {
                    if let Some(culture) = culture_of(code) {
                        add(culture, text);
                    }
                }
            }
        }
    }
    for child in ordered(&node.children) {
        text_data_units(ids, child, runtime, out);
    }
}

/// Write one XLIFF 1.2 document the way alc's `XliffOutputter` does.
fn xliff_document(original: &str, target_language: &str, units: &[TransUnit]) -> Vec<u8> {
    let mut xml = format!(
        "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<xliff version=\"1.2\" \
         xmlns=\"urn:oasis:names:tc:xliff:document:1.2\" \
         xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
         xsi:schemaLocation=\"urn:oasis:names:tc:xliff:document:1.2 \
         xliff-core-1.2-transitional.xsd\">\n  <file datatype=\"xml\" \
         source-language=\"en-US\" target-language=\"{target_language}\" original=\"{}\">\n    \
         <body>\n      <group id=\"body\">\n",
        xml_escape_attr(original)
    );
    for unit in units {
        xml.push_str(&format!("        <trans-unit id=\"{}\"", unit.id));
        if let Some(width) = unit.max_length {
            xml.push_str(&format!(" maxwidth=\"{width}\""));
        }
        let translate = if unit.locked { "no" } else { "yes" };
        xml.push_str(&format!(
            " size-unit=\"char\" translate=\"{translate}\" xml:space=\"preserve\""
        ));
        if let Some(target) = &unit.object_target {
            xml.push_str(&format!(" al-object-target=\"{target}\""));
        }
        xml.push_str(">\n");
        push_text_element(&mut xml, "source", &unit.source);
        if let Some(target) = unit.target.as_ref().filter(|target| !target.is_empty()) {
            push_text_element(&mut xml, "target", target);
        }
        for (from, priority, note) in [
            ("Developer", 2, &unit.comment),
            ("Xliff Generator", 3, &unit.note),
        ] {
            xml.push_str(&format!(
                "          <note from=\"{from}\" annotates=\"general\" priority=\"{priority}\">{}</note>\n",
                xml_escape_text(note)
            ));
        }
        xml.push_str("        </trans-unit>\n");
    }
    xml.push_str("      </group>\n    </body>\n  </file>\n</xliff>");
    xml.into_bytes()
}

fn push_text_element(xml: &mut String, name: &str, value: &str) {
    xml.push_str(&format!(
        "          <{name}>{}</{name}>\n",
        xml_escape_text(value)
    ));
}
