//! Completion at property names and property values.
//!
//! The values and names come from `al_syntax::property_catalog`, which is
//! generated from the compiler's own property tables. Values follow the order
//! of the AL extension for VS Code (`PropertyValueCompletionProvider`):
//! Boolean, enum options, image names, object references, field lists, then
//! nothing for free text. A value position never offers built-in functions.

use url::Url;

use super::completions::{matching_object_symbols, needs_quoting, CompletionEntry, CompletionKind};
use super::Position;
use crate::resolution;
use al_symbols::ObjectKind;
use al_syntax::property_catalog::{property_catalog, Modification, PropertyInfo};
use al_syntax::property_position::{
    completion_site_with_tree, CompletionSite, Frame, PropertyPosition, TokenKind, TypeSlot,
};
use al_workspace::{Workspace, WorkspaceStateError};

/// Completions when the cursor is at a property name or value, `None` when
/// it is anywhere else.
pub(crate) fn property_completions(
    index: Option<(&Workspace, &Url)>,
    text: &str,
    position: Position,
    tree: Option<&tree_sitter::Tree>,
) -> Result<Option<Vec<CompletionEntry>>, WorkspaceStateError> {
    let at = match completion_site_with_tree(text, position.line, position.character, tree) {
        CompletionSite::Silent => return Ok(Some(Vec::new())),
        CompletionSite::Expression => return Ok(None),
        CompletionSite::Property(at) => at,
        CompletionSite::Type { slot, prefix } => return Ok(Some(type_items(slot, &prefix))),
        CompletionSite::Modifier { keyword, prefix } => {
            return Ok(Some(
                keyword
                    .starts_with(&prefix.to_ascii_lowercase())
                    .then(|| entry(keyword, CompletionKind::Keyword, None))
                    .into_iter()
                    .collect(),
            ));
        }
        CompletionSite::Object {
            keyword,
            prefix,
            open_quote,
        } => {
            let Some((workspace, uri)) = index else {
                return Ok(None);
            };
            let kind = match keyword.as_str() {
                "record" | "database" => ObjectKind::Table,
                "testpage" => ObjectKind::Page,
                "testrequestpage" => ObjectKind::Report,
                _ => {
                    let Ok(kind) = keyword.parse::<ObjectKind>() else {
                        return Ok(Some(Vec::new()));
                    };
                    kind.base_kind().unwrap_or(kind)
                }
            };
            return Ok(Some(objects(
                workspace, uri, kind, &prefix, open_quote, false,
            )));
        }
        CompletionSite::Trigger { frames, subtype } => {
            return Ok(Some(trigger_items(&frames, subtype.as_deref())))
        }
        CompletionSite::Attribute {
            owner,
            subtype,
            variable,
        } => return Ok(Some(attribute_items(&owner, subtype.as_deref(), variable))),
    };
    // A value in a block this table does not know still takes a property
    // value: look the property up in every table.
    let container = match (Container::of(at.frames()), &at) {
        (Some(container), _) => container,
        (None, PropertyPosition::Value { .. }) => Container {
            contexts: Vec::new(),
            modification: Modification::Owner,
            sections: Vec::new(),
        },
        (None, PropertyPosition::Name { .. }) => return Ok(None),
    };
    let items = match &at {
        PropertyPosition::Name { .. } => {
            let value_follows = rest_of_line(text, position).trim_start().starts_with('=');
            name_items(&container, value_follows)
        }
        PropertyPosition::Value {
            property,
            value,
            prefix,
            open_quote,
            ..
        } => {
            let Some(info) = container.property(property) else {
                return Ok(Some(Vec::new()));
            };
            // These values depend only on the shipped compiler tables. Other
            // parsers can resolve names or fields and need a complete index.
            match info.parser.as_str() {
                "Boolean" => return Ok(Some(booleans())),
                "EnumLiteral" => {
                    return Ok(Some(
                        info.options
                            .iter()
                            .filter(|option| option.deprecated.is_none())
                            .map(|option| {
                                entry(
                                    &option.name,
                                    CompletionKind::EnumMember,
                                    Some(format!("{} value", info.name)),
                                )
                            })
                            .collect(),
                    ))
                }

                _ => (),
            }
            let Some((workspace, uri)) = index else {
                return Ok(None);
            };
            let request = ValueRequest {
                workspace,
                uri,
                text,
                position,
                frames: at.frames(),
                container: &container,
                value,
                prefix,
                open_quote: *open_quote,
            };
            request.items(info)?
        }
    };
    Ok(Some(items))
}

fn rest_of_line(text: &str, position: Position) -> &str {
    let Some(line) = text.split('\n').nth(position.line as usize) else {
        return "";
    };
    let byte = al_syntax::utf16_col_to_byte_offset(line, position.character as usize);
    &line[byte.min(line.len())..]
}

/// The declaration the cursor is in and the property tables that apply to it.
struct Container {
    /// Compiler property table names, for example `Field` or `PageAction`.
    contexts: Vec<&'static str>,
    modification: Modification,
    /// Section and member keywords that may start a statement here.
    sections: Vec<&'static str>,
}

const MEMBERS: &[&str] = &["trigger", "procedure", "var", "local", "internal"];
const EXTENSION_CHANGES: &[&str] = &[
    "addfirst",
    "addlast",
    "addafter",
    "addbefore",
    "modify",
    "movefirst",
    "movelast",
    "moveafter",
    "movebefore",
];
const PAGE_CONTROLS: &[&str] = &[
    "field",
    "group",
    "repeater",
    "cuegroup",
    "fixed",
    "grid",
    "part",
    "systempart",
    "chartpart",
    "usercontrol",
    "label",
];
const PAGE_ACTIONS: &[&str] = &[
    "action",
    "group",
    "separator",
    "actionref",
    "customaction",
    "systemaction",
    "fileuploadaction",
];
const PAGE_CONTROL_CONTEXTS: &[&str] = &[
    "PageField",
    "PageGroup",
    "PagePart",
    "PageSystemPart",
    "PageChartPart",
    "PageUserControl",
    "PageLabel",
    "PageArea",
];
const PAGE_ACTION_CONTEXTS: &[&str] = &[
    "PageAction",
    "PageActionGroup",
    "PageActionArea",
    "PageActionRef",
    "PageCustomAction",
    "PageSystemAction",
    "PageFileUploadAction",
    "PageActionSeparator",
];

fn joined(parts: &[&[&'static str]]) -> Vec<&'static str> {
    parts.iter().flat_map(|part| part.iter().copied()).collect()
}

impl Container {
    /// The container of the innermost frame. Microsoft's parser picks the
    /// property table by the declaration keyword and, for `area`, `group`,
    /// `field`, `dataitem`, `column` and `layout`, by the section around it.
    fn of(frames: &[Frame]) -> Option<Self> {
        let object = frames.first()?.keyword.as_str();
        let is_extension = object.ends_with("extension");
        let customization = matches!(object, "pagecustomization" | "profile" | "profileextension");
        let inside = |keyword: &str| frames.iter().any(|frame| frame.keyword == keyword);
        let extension_changes: &[&'static str] = if is_extension || customization {
            EXTENSION_CHANGES
        } else {
            &[]
        };
        let container = |contexts: Vec<&'static str>, sections: Vec<&'static str>| Container {
            contexts,
            modification: Modification::Owner,
            sections,
        };

        if frames.len() == 1 {
            let (contexts, sections): (&[&'static str], Vec<&'static str>) = match object {
                "table" | "tableextension" => (
                    &["Table"],
                    joined(&[&["fields", "keys", "fieldgroups"], MEMBERS]),
                ),
                "page" | "pageextension" => (
                    &["Page"],
                    joined(&[&["layout", "actions", "views", "analysisviews"], MEMBERS]),
                ),
                "report" => (
                    &["Report"],
                    joined(&[&["dataset", "requestpage", "rendering", "labels"], MEMBERS]),
                ),
                "reportextension" => (
                    &["ReportExtension"],
                    joined(&[&["dataset", "requestpage", "rendering", "labels"], MEMBERS]),
                ),
                "query" => (&["Query"], joined(&[&["elements"], MEMBERS])),
                "xmlport" => (&["XmlPort"], joined(&[&["schema", "requestpage"], MEMBERS])),
                "codeunit" => (&["Codeunit"], MEMBERS.to_vec()),
                "enum" | "enumextension" => (&["EnumType"], vec!["value"]),
                "interface" => (&["Interface"], vec!["procedure"]),
                "permissionset" => (&["PermissionSet"], Vec::new()),
                "permissionsetextension" => (&["PermissionSetExtension"], Vec::new()),
                "entitlement" => (&["Entitlement"], Vec::new()),
                "profile" | "profileextension" => (&["Profile"], Vec::new()),
                "pagecustomization" => (
                    &["PageCustomizationObject"],
                    vec!["layout", "actions", "views"],
                ),
                "controladdin" => (&["ControlAddInObject"], vec!["event", "procedure"]),
                "dotnet" => (&[], vec!["assembly"]),
                _ => return None,
            };
            // reportextension and permissionsetextension have property tables
            // of their own.
            let own_table = matches!(object, "reportextension" | "permissionsetextension");
            let modification = if is_extension && !own_table {
                Modification::Extension
            } else {
                Modification::Owner
            };
            return Some(Container {
                contexts: contexts.to_vec(),
                modification,
                sections,
            });
        }

        let innermost = frames.last()?.keyword.as_str();
        let in_actions = inside("actions");
        let in_query = object == "query";
        let result = match innermost {
            "fields" => container(Vec::new(), joined(&[&["field"], extension_changes])),
            "keys" => container(Vec::new(), joined(&[&["key"], extension_changes])),
            "fieldgroups" => container(Vec::new(), joined(&[&["fieldgroup"], extension_changes])),
            "field" if matches!(object, "table" | "tableextension") => {
                container(vec!["Field"], vec!["trigger"])
            }
            "field" => container(vec!["PageField"], vec!["trigger"]),
            "key" => container(vec!["Key"], Vec::new()),
            "fieldgroup" => container(vec!["FieldGroup"], Vec::new()),
            "layout" if inside("rendering") => container(vec!["ReportLayout"], Vec::new()),
            "layout" => container(Vec::new(), joined(&[&["area"], extension_changes])),
            "actions" => container(Vec::new(), joined(&[&["area"], extension_changes])),
            "views" => container(Vec::new(), joined(&[&["view"], extension_changes])),
            "area" if in_actions => container(vec!["PageActionArea"], PAGE_ACTIONS.to_vec()),
            "area" => container(vec!["PageArea"], PAGE_CONTROLS.to_vec()),
            "group" if in_actions => container(vec!["PageActionGroup"], PAGE_ACTIONS.to_vec()),
            "group" | "repeater" | "cuegroup" | "fixed" | "grid" => {
                container(vec!["PageGroup"], PAGE_CONTROLS.to_vec())
            }
            "part" => container(vec!["PagePart"], Vec::new()),
            "systempart" => container(vec!["PageSystemPart"], Vec::new()),
            "chartpart" => container(vec!["PageChartPart"], Vec::new()),
            "usercontrol" => container(vec!["PageUserControl"], vec!["trigger"]),
            "label" => container(vec!["PageLabel"], Vec::new()),
            "action" => container(vec!["PageAction"], vec!["trigger"]),
            "separator" => container(vec!["PageActionSeparator"], Vec::new()),
            "actionref" => container(vec!["PageActionRef"], Vec::new()),
            "customaction" => container(vec!["PageCustomAction"], Vec::new()),
            "systemaction" => container(vec!["PageSystemAction"], vec!["trigger"]),
            "fileuploadaction" => container(vec!["PageFileUploadAction"], vec!["trigger"]),
            "view" => container(vec!["PageView"], Vec::new()),
            "analysisviews" => {
                container(Vec::new(), joined(&[&["analysisview"], extension_changes]))
            }
            "analysisview" => container(vec!["PageAnalysisView"], Vec::new()),
            "dataset" => container(Vec::new(), joined(&[&["dataitem"], extension_changes])),
            "elements" => container(Vec::new(), vec!["dataitem"]),
            "dataitem" if in_query => {
                container(vec!["QueryDataItem"], vec!["column", "filter", "dataitem"])
            }
            "dataitem" => container(
                vec!["ReportDataItem"],
                vec!["column", "dataitem", "trigger"],
            ),
            "column" if in_query => container(vec!["QueryColumn"], Vec::new()),
            "column" => container(vec!["ReportColumn"], vec!["trigger"]),
            "filter" if in_query => container(vec!["QueryFilter"], Vec::new()),
            "requestpage" => container(
                vec!["RequestPage"],
                joined(&[&["layout", "actions"], MEMBERS]),
            ),
            "rendering" => container(Vec::new(), vec!["layout"]),
            "schema" => container(Vec::new(), vec!["textelement", "tableelement"]),
            "textelement" => container(
                vec!["XmlPortTextElement"],
                vec![
                    "textelement",
                    "tableelement",
                    "fieldelement",
                    "textattribute",
                    "trigger",
                ],
            ),
            "tableelement" => container(
                vec!["XmlPortTableElement"],
                vec![
                    "textelement",
                    "tableelement",
                    "fieldelement",
                    "fieldattribute",
                    "textattribute",
                    "trigger",
                ],
            ),
            "fieldelement" => container(
                vec!["XmlPortFieldElement"],
                vec!["fieldattribute", "textattribute", "trigger"],
            ),
            "fieldattribute" => container(vec!["XmlPortFieldAttribute"], vec!["trigger"]),
            "textattribute" => container(vec!["XmlPortTextAttribute"], vec!["trigger"]),
            "value" => container(vec!["EnumValue"], Vec::new()),
            "assembly" => container(vec!["DotNetAssembly"], vec!["type"]),
            "type" if inside("assembly") => container(vec!["DotNetTypeDeclaration"], Vec::new()),
            "modify" => {
                let contexts = if in_actions {
                    PAGE_ACTION_CONTEXTS.to_vec()
                } else if inside("views") {
                    vec!["PageView"]
                } else if inside("layout") {
                    PAGE_CONTROL_CONTEXTS.to_vec()
                } else if inside("fields") {
                    vec!["Field"]
                } else if inside("dataset") {
                    vec!["ReportDataItem", "ReportColumn"]
                } else {
                    Vec::new()
                };
                Container {
                    contexts,
                    modification: if customization {
                        Modification::Customization
                    } else {
                        Modification::Extension
                    },
                    sections: vec!["trigger"],
                }
            }
            "addfirst" | "addlast" | "addafter" | "addbefore" if in_actions => {
                container(Vec::new(), PAGE_ACTIONS.to_vec())
            }
            "addfirst" | "addlast" | "addafter" | "addbefore" if inside("dataset") => {
                container(Vec::new(), vec!["column", "dataitem"])
            }
            "addfirst" | "addlast" | "addafter" | "addbefore" => {
                container(Vec::new(), PAGE_CONTROLS.to_vec())
            }
            _ => return None,
        };
        Some(result)
    }

    /// The property called `name` in this container, or in any table when
    /// none of this container's tables has it.
    fn property(&self, name: &str) -> Option<&'static PropertyInfo> {
        let catalog = property_catalog();
        self.contexts
            .iter()
            .find_map(|context| catalog.find(context, name))
            .or_else(|| catalog.find_anywhere(name))
    }
}

fn entry(label: &str, kind: CompletionKind, detail: Option<String>) -> CompletionEntry {
    CompletionEntry {
        label: label.to_string(),
        kind,
        detail,
        documentation: None,
        insert_text: None,
        sort_text: None,
        deprecated: false,
    }
}

fn objects(
    workspace: &Workspace,
    uri: &Url,
    kind: ObjectKind,
    prefix: &str,
    open_quote: bool,
    role_centers: bool,
) -> Vec<CompletionEntry> {
    // An object list has thousands of entries with the Base Application,
    // and the response says it is complete, so it goes out uncapped.
    let access = crate::resolution::visibility::PackageAccess::at(workspace, Some(uri));
    matching_object_symbols(workspace, kind, prefix, |object| {
        access.object(object)
            && (!role_centers
                || object.properties.is_empty()
                || object.properties.iter().any(|property| {
                    property.name.eq_ignore_ascii_case("PageType")
                        && property.value.eq_ignore_ascii_case("RoleCenter")
                }))
    })
    .into_iter()
    .map(|object| CompletionEntry {
        deprecated: object.deprecated,
        insert_text: (!open_quote && needs_quoting(&object.name))
            .then(|| format!("\"{}\"", object.name.replace('"', "\"\""))),
        ..entry(
            &object.name,
            CompletionKind::Class,
            Some(format!("{} {}", kind, object.id)),
        )
    })
    .collect()
}

fn type_items(slot: TypeSlot, prefix: &str) -> Vec<CompletionEntry> {
    if slot == TypeSlot::Field {
        return property_catalog()
            .field_types
            .iter()
            .map(|name| entry(name, CompletionKind::Keyword, None))
            .collect();
    }
    // The grammar also accepts layout keywords and compiler placeholders.
    // Use the compiler's spelling and keep declaration-only Label separate.
    let prefix = prefix.to_ascii_lowercase();
    al_syntax::language_data::keywords()
        .r#type
        .iter()
        .filter(|ty| ty.keyword.starts_with(&prefix))
        .filter_map(|ty| al_syntax::language_data::nav_type_kind_name(&ty.keyword))
        .filter(|name| !matches!(*name, "None" | "Joker" | "Table"))
        .chain((slot == TypeSlot::Variable && "label".starts_with(&prefix)).then_some("Label"))
        .filter(|name| match slot {
            TypeSlot::DictionaryKey => matches!(
                *name,
                "BigInteger"
                    | "Boolean"
                    | "Byte"
                    | "Char"
                    | "Code"
                    | "Date"
                    | "DateTime"
                    | "Decimal"
                    | "Duration"
                    | "Guid"
                    | "Integer"
                    | "Option"
                    | "Text"
                    | "Time"
            ),
            TypeSlot::Signature | TypeSlot::Element => *name != "TextConst",
            _ => true,
        })
        .map(|name| {
            let mut item = entry(name, CompletionKind::Keyword, Some("AL type".into()));
            if matches!(
                name,
                "Record"
                    | "Text"
                    | "Code"
                    | "Integer"
                    | "Boolean"
                    | "Decimal"
                    | "Date"
                    | "Enum"
                    | "Codeunit"
                    | "List"
                    | "Dictionary"
            ) {
                item.sort_text = Some(format!("0_{}", name.to_ascii_lowercase()));
            }
            item
        })
        .collect()
}

fn attribute_items(owner: &str, subtype: Option<&str>, variable: bool) -> Vec<CompletionEntry> {
    property_catalog()
        .attributes
        .iter()
        .filter(|attr| {
            attr.owner
                .as_deref()
                .is_none_or(|kind| kind.eq_ignore_ascii_case(owner))
        })
        .filter(|attr| {
            attr.subtype
                .as_deref()
                .is_none_or(|kind| subtype.is_some_and(|actual| actual.eq_ignore_ascii_case(kind)))
        })
        // A method may start directly after the last variable declaration.
        .filter(|attr| {
            attr.target
                .split(", ")
                .any(|target| target == "Method" || variable && target == "Variable")
        })
        .map(|attr| {
            entry(
                &attr.name,
                CompletionKind::Keyword,
                Some("AL attribute".into()),
            )
        })
        .collect()
}

fn trigger_items(frames: &[Frame], subtype: Option<&str>) -> Vec<CompletionEntry> {
    let Some(container) = Container::of(frames) else {
        return Vec::new();
    };
    let object = frames[0].keyword.as_str();
    let inner = frames[frames.len() - 1].keyword.as_str();
    // The compiler has distinct syntax kinds for modifying an existing
    // control and declaring a new one, even when property names overlap.
    let key = if frames.len() == 1 {
        format!("{object}Object")
    } else if inner == "modify" {
        match frames
            .iter()
            .rev()
            .map(|frame| frame.keyword.as_str())
            .find(|kw| matches!(*kw, "fields" | "actions" | "dataset" | "layout"))
        {
            Some("fields") => "FieldModification",
            Some("actions") => "ActionModifyChange",
            Some("dataset") => "ReportExtensionModifyChange",
            Some("layout") => "ControlModifyChange",
            _ => return Vec::new(),
        }
        .to_string()
    } else if inner == "requestpage" && object == "reportextension" {
        "RequestPageExtension".to_string()
    } else {
        container
            .contexts
            .first()
            .copied()
            .unwrap_or_default()
            .to_string()
    };
    property_catalog()
        .triggers
        .iter()
        .find(|(kind, _)| kind.eq_ignore_ascii_case(&key))
        .into_iter()
        .flat_map(|(_, names)| names)
        .filter(|name| {
            if object != "codeunit" {
                return true;
            }
            match subtype {
                Some("install") => name.starts_with("OnInstall"),
                Some("upgrade") => {
                    name.contains("Upgrade") || name.starts_with("OnCheckPreconditions")
                }
                Some("testrunner") => name.ends_with("TestRun") || *name == "OnRun",
                _ => *name == "OnRun",
            }
        })
        .map(|name| entry(name, CompletionKind::Method, Some("AL trigger".into())))
        .collect()
}

fn name_items(container: &Container, value_follows: bool) -> Vec<CompletionEntry> {
    let catalog = property_catalog();
    let mut items: Vec<CompletionEntry> = container
        .contexts
        .iter()
        .flat_map(|context| catalog.context(context))
        .filter(|property| property.deprecated.is_none())
        .filter(|property| property.allowed_in(container.modification))
        .map(|property| CompletionEntry {
            insert_text: (!value_follows).then(|| format!("{} = ", property.name)),
            ..entry(
                &property.name,
                CompletionKind::Property,
                Some(format!("{} property", property.type_name)),
            )
        })
        .collect();
    items.extend(
        container
            .sections
            .iter()
            .map(|keyword| entry(keyword, CompletionKind::Keyword, None)),
    );
    items
}

struct ValueRequest<'a> {
    workspace: &'a Workspace,
    uri: &'a Url,
    text: &'a str,
    position: Position,
    frames: &'a [Frame],
    container: &'a Container,
    value: &'a [al_syntax::property_position::Token],
    prefix: &'a str,
    open_quote: bool,
}

const RUN_OBJECT_KINDS: &[(&str, al_symbols::ObjectKind)] = &[
    ("Page", al_symbols::ObjectKind::Page),
    ("Report", al_symbols::ObjectKind::Report),
    ("Codeunit", al_symbols::ObjectKind::Codeunit),
    ("XmlPort", al_symbols::ObjectKind::XmlPort),
    ("Query", al_symbols::ObjectKind::Query),
];

pub(super) fn booleans() -> Vec<CompletionEntry> {
    ["true", "false"]
        .iter()
        .map(|value| entry(value, CompletionKind::Value, Some("Boolean".to_string())))
        .collect()
}

impl ValueRequest<'_> {
    fn items(&self, info: &PropertyInfo) -> Result<Vec<CompletionEntry>, WorkspaceStateError> {
        // `Caption = 'Text', Comment = ...`: a label takes Comment, Locked
        // and MaxLength after its text.
        if matches!(info.parser.as_str(), "Label" | "Multilanguage") {
            return Ok(self.label_items());
        }
        let items = match info.parser.as_str() {
            "Image" => self.image_items(),
            "ObjectReference" => {
                let kind = info
                    .object_kind
                    .as_deref()
                    .and_then(|kind| kind.parse().ok());
                match kind {
                    Some(kind) => {
                        let role_centers = info.name.eq_ignore_ascii_case("RoleCenter");
                        self.object_items(kind, role_centers)
                    }
                    None => Vec::new(),
                }
            }
            "QualifiedObjectReference" => self.run_object_items(),
            "TableRelation" => self.table_relation_items()?,
            "CommaSeparatedObjectNameReferences" => {
                match info.value_kind.as_deref().or(info.object_kind.as_deref()) {
                    Some(kind) => match kind.parse() {
                        Ok(kind) => self.object_items(kind, false),
                        Err(_) => Vec::new(),
                    },
                    None => Vec::new(),
                }
            }
            "CommaSeparated" if info.value_kind.as_deref() == Some("Field") => {
                match self.table_name() {
                    Some(table) => self.field_items(&table, |_| true)?,
                    None => Vec::new(),
                }
            }
            "ClientSideBooleanExpression" => self.boolean_expression_items()?,
            _ => Vec::new(),
        };
        Ok(items)
    }

    fn label_items(&self) -> Vec<CompletionEntry> {
        let Some(comma) = self
            .value
            .iter()
            .rposition(|token| token.kind == TokenKind::Punct(','))
        else {
            return Vec::new();
        };
        match &self.value[comma + 1..] {
            [] => ["Comment", "Locked", "MaxLength"]
                .iter()
                .map(|name| CompletionEntry {
                    insert_text: Some(format!("{name} = ")),
                    ..entry(name, CompletionKind::Property, None)
                })
                .collect(),
            [name, equals]
                if equals.kind == TokenKind::Punct('=')
                    && name.text.eq_ignore_ascii_case("Locked") =>
            {
                booleans()
            }
            _ => Vec::new(),
        }
    }

    fn image_items(&self) -> Vec<CompletionEntry> {
        let images = &property_catalog().images;
        let names: Vec<&String> = if self.container.contexts.contains(&"PageField") {
            images.field_cue_group.iter().collect()
        } else if self.container.contexts.contains(&"PageActionGroup") {
            images
                .action
                .iter()
                .chain(&images.role_center_action_group)
                .collect()
        } else if self.container.contexts.contains(&"PageGroup") {
            images.action_cue_group.iter().collect()
        } else {
            images.action.iter().collect()
        };
        names
            .into_iter()
            .map(|name| entry(name, CompletionKind::Value, Some("Image".to_string())))
            .collect()
    }

    fn object_items(
        &self,
        kind: al_symbols::ObjectKind,
        role_centers: bool,
    ) -> Vec<CompletionEntry> {
        objects(
            self.workspace,
            self.uri,
            kind,
            self.prefix,
            self.open_quote,
            role_centers,
        )
    }

    /// `RunObject = Page "Customer List"`: the object kind first, then the
    /// objects of that kind.
    fn run_object_items(&self) -> Vec<CompletionEntry> {
        match self.value {
            [] => RUN_OBJECT_KINDS
                .iter()
                .map(|(keyword, _)| entry(keyword, CompletionKind::Keyword, None))
                .collect(),
            [kind] if kind.kind == TokenKind::Word => RUN_OBJECT_KINDS
                .iter()
                .find(|(keyword, _)| keyword.eq_ignore_ascii_case(&kind.text))
                .map(|(_, kind)| self.object_items(*kind, false))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// `TableRelation = Customer` offers tables, `TableRelation = Customer.`
    /// the fields of that table. Conditions and filters get nothing.
    fn table_relation_items(&self) -> Result<Vec<CompletionEntry>, WorkspaceStateError> {
        match self.value {
            [] => Ok(self.object_items(al_symbols::ObjectKind::Table, false)),
            [table, dot]
                if dot.kind == TokenKind::Punct('.')
                    && matches!(table.kind, TokenKind::Word | TokenKind::Quoted) =>
            {
                self.field_items(&table.text, |_| true)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// `Editable = ` on a page control takes an expression: VS Code offers
    /// the expression symbols there. Built-in functions do not return a value
    /// the client can evaluate, so this offers true, false and the object's
    /// Boolean variables and source table fields.
    fn boolean_expression_items(&self) -> Result<Vec<CompletionEntry>, WorkspaceStateError> {
        let mut items = booleans();
        if let Some((file_text, tree)) =
            al_source::parsing::get_or_parse(&self.workspace.documents, self.uri)
        {
            let resolver = al_syntax::TypeResolver::new(&tree, &file_text);
            for variable in resolver.variables_at(self.position.into()) {
                if variable.scope == al_syntax::VariableScope::Global
                    && variable.type_name.eq_ignore_ascii_case("Boolean")
                {
                    items.push(entry(
                        &variable.name,
                        CompletionKind::Variable,
                        Some("Boolean".to_string()),
                    ));
                }
            }
        }
        if let Some(table) = self.table_name() {
            items.extend(self.field_items(&table, |detail| {
                detail.is_some_and(|detail| detail.eq_ignore_ascii_case("Boolean"))
            })?);
        }
        Ok(items)
    }

    fn field_items(
        &self,
        table: &str,
        keep: impl Fn(Option<&str>) -> bool,
    ) -> Result<Vec<CompletionEntry>, WorkspaceStateError> {
        let receiver = resolution::ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some(table.to_string()),
        };
        let items = resolution::completion::field_items(
            self.workspace,
            &receiver,
            (self.uri, self.position),
        )?;
        Ok(items
            .into_iter()
            .filter(|item| item.kind == resolution::CompletionCandidateKind::Field)
            .filter(|item| keep(item.detail.as_deref()))
            .map(|item| CompletionEntry {
                label: item.label,
                kind: CompletionKind::Field,
                detail: item.detail,
                documentation: item.documentation,
                insert_text: if self.open_quote {
                    None
                } else {
                    item.insert_text
                },
                sort_text: None,
                deprecated: item.deprecated,
            })
            .collect())
    }

    /// The table whose fields the position can name: the table itself, the
    /// table an extension extends, a page's source table, or the table of
    /// the nearest data item or table element.
    fn table_name(&self) -> Option<String> {
        let nearest = self
            .frames
            .iter()
            .rev()
            .find(|frame| matches!(frame.keyword.as_str(), "dataitem" | "tableelement"));
        if let Some(frame) = nearest {
            return frame.args.get(1).cloned().filter(|table| !table.is_empty());
        }
        let object = self.frames.first()?;
        let extended = || {
            object
                .words
                .iter()
                .position(|word| word.eq_ignore_ascii_case("extends"))
                .and_then(|index| object.words.get(index + 1).cloned())
        };
        match object.keyword.as_str() {
            "table" => object.words.get(2).cloned(),
            "tableextension" => extended(),
            "page" => self.page_source_table(object),
            "pageextension" => {
                let page = extended()?;
                self.workspace
                    .symbols
                    .get_by_name(&page)
                    .into_iter()
                    .filter(|entry| entry.kind == al_symbols::ObjectKind::Page)
                    .find_map(|entry| {
                        entry
                            .properties
                            .iter()
                            .find(|property| property.name.eq_ignore_ascii_case("SourceTable"))
                            .map(|property| property.value.trim_matches('"').to_string())
                    })
            }
            _ => None,
        }
    }

    fn page_source_table(&self, page: &Frame) -> Option<String> {
        if let Some((text, tree)) =
            al_source::parsing::get_or_parse(&self.workspace.documents, self.uri)
                .filter(|(text, _)| text.as_str() == self.text)
        {
            if let Some(object) =
                al_syntax::find_node_at_position(&tree, &text, self.position.into()).and_then(
                    |node| {
                        al_syntax::binding::ancestors(node)
                            .find(|n| n.kind() == "object_declaration")
                    },
                )
            {
                return al_syntax::binding::object_property(object, text.as_bytes(), "SourceTable");
            }
        }

        // With closing braces still missing the parser can lose the object.
        // Validate candidate assignments with the same scanner as the cursor
        // so a comment, a nested block or a sibling page cannot supply Rec.
        let before =
            al_syntax::context::prefix_at(self.text, self.position.line, self.position.character)?;
        for (equals, _) in before.rmatch_indices('=') {
            if !al_syntax::extract_last_identifier(&before[..equals])
                .eq_ignore_ascii_case("SourceTable")
            {
                continue;
            }
            // Scan up to the terminator so comments are skipped and quoted
            // names decoded. A bare word touching the offset is the prefix.
            let rhs = before[equals + 1..].trim_start();
            let end = before.len() - rhs.len() + rhs.find([';', '\n']).unwrap_or(rhs.len());
            let Some(PropertyPosition::Value {
                frames,
                property,
                value,
                prefix,
                open_quote,
            }) = al_syntax::property_position::property_position_at(before, end)
            else {
                continue;
            };
            if !property.eq_ignore_ascii_case("SourceTable") || frames.len() != 1 {
                continue;
            }
            if &frames[0] != page || open_quote {
                return None;
            }
            // The receiver resolver splits only on unquoted dots. Restore
            // quotes inside a qualified reference, but pass a standalone
            // name decoded for the symbol index.
            let mut reference = String::new();
            let mut tokens = value.iter();
            while let Some(name) = tokens.next() {
                if name.open || name.text.is_empty() {
                    return None;
                }
                match name.kind {
                    TokenKind::Quoted if value.len() > 1 => {
                        reference.push('"');
                        reference.push_str(&name.text.replace('"', "\"\""));
                        reference.push('"');
                    }
                    TokenKind::Word | TokenKind::Quoted => reference.push_str(&name.text),
                    _ => return None,
                }
                let Some(dot) = tokens.next() else {
                    return prefix.is_empty().then_some(reference);
                };
                if dot.kind != TokenKind::Punct('.') {
                    return None;
                }
                reference.push('.');
            }
            if prefix.is_empty() {
                return None;
            }
            reference.push_str(&prefix);
            return Some(reference);
        }
        None
    }
}
