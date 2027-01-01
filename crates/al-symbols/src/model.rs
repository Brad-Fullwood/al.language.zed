//! AL symbol model types.
//!
//! These types represent the public API surface of AL objects as found in
//! `SymbolReference.json` inside `.app` packages. The intermediate
//! `SymbolReferenceJson` struct maps the raw JSON shape, then converts to
//! a flat `Vec<SymbolEntry>`.

use al_syntax::IdentifierText;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum ObjectKind {
    #[default]
    Table,
    TableExtension,
    Page,
    PageExtension,
    Codeunit,
    Report,
    ReportExtension,
    XmlPort,
    Query,
    Enum,
    EnumExtension,
    Interface,
    PermissionSet,
    PermissionSetExtension,
    Profile,
    PageCustomization,
    ControlAddIn,
    Entitlement,
    /// `profileextension "X" extends "Y"` extends a profile's customizations.
    ProfileExtension,
    /// `dotnet { ... }` assembly-declaration blocks.
    DotNet,
}

/// A string that names no AL object kind.
///
/// The message lists the base keywords from `object_types.json` rather than a
/// second hand-kept list, so a kind added to the data file appears here without
/// an edit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Unknown object kind: '{name}'. Valid kinds: {}(and their extension variants)",
    base_object_keywords()
)]
pub struct UnknownObjectKind {
    pub name: String,
}

fn base_object_keywords() -> String {
    al_syntax::language_data::object_types()
        .iter()
        .map(|kind| format!("{}, ", kind.keyword))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationIdError {
    #[error("{kind} declarations require a numeric object ID")]
    Missing { kind: ObjectKind },
    #[error("{kind} object ID {id} is outside the supported 32-bit range")]
    OutOfRange { kind: ObjectKind, id: i64 },
    #[error("{kind} declarations are name-scoped and must not declare numeric object ID {id}")]
    Unexpected { kind: ObjectKind, id: i64 },
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            ObjectKind::Table => "Table",
            ObjectKind::TableExtension => "TableExtension",
            ObjectKind::Page => "Page",
            ObjectKind::PageExtension => "PageExtension",
            ObjectKind::Codeunit => "Codeunit",
            ObjectKind::Report => "Report",
            ObjectKind::ReportExtension => "ReportExtension",
            ObjectKind::XmlPort => "XmlPort",
            ObjectKind::Query => "Query",
            ObjectKind::Enum => "Enum",
            ObjectKind::EnumExtension => "EnumExtension",
            ObjectKind::Interface => "Interface",
            ObjectKind::PermissionSet => "PermissionSet",
            ObjectKind::PermissionSetExtension => "PermissionSetExtension",
            ObjectKind::Profile => "Profile",
            ObjectKind::PageCustomization => "PageCustomization",
            ObjectKind::ControlAddIn => "ControlAddIn",
            ObjectKind::Entitlement => "Entitlement",
            ObjectKind::ProfileExtension => "ProfileExtension",
            ObjectKind::DotNet => "DotNet",
        };
        f.write_str(s)
    }
}

impl FromStr for ObjectKind {
    type Err = UnknownObjectKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "table" => Ok(ObjectKind::Table),
            "tableextension" | "table_extension" | "table-extension" => {
                Ok(ObjectKind::TableExtension)
            }
            "page" => Ok(ObjectKind::Page),
            "pageextension" | "page_extension" | "page-extension" => Ok(ObjectKind::PageExtension),
            "codeunit" => Ok(ObjectKind::Codeunit),
            "report" => Ok(ObjectKind::Report),
            "reportextension" | "report_extension" | "report-extension" => {
                Ok(ObjectKind::ReportExtension)
            }
            "xmlport" => Ok(ObjectKind::XmlPort),
            "query" => Ok(ObjectKind::Query),
            "enum" => Ok(ObjectKind::Enum),
            "enumextension" | "enum_extension" | "enum-extension" => Ok(ObjectKind::EnumExtension),
            "interface" => Ok(ObjectKind::Interface),
            "permissionset" | "permission_set" | "permission-set" => Ok(ObjectKind::PermissionSet),
            "permissionsetextension" | "permission_set_extension" | "permission-set-extension" => {
                Ok(ObjectKind::PermissionSetExtension)
            }
            "profile" => Ok(ObjectKind::Profile),
            "pagecustomization" | "page_customization" | "page-customization" => {
                Ok(ObjectKind::PageCustomization)
            }
            "controladdin" | "control_addin" | "control-addin" => Ok(ObjectKind::ControlAddIn),
            "entitlement" => Ok(ObjectKind::Entitlement),
            "profileextension" | "profile_extension" | "profile-extension" => {
                Ok(ObjectKind::ProfileExtension)
            }
            "dotnet" => Ok(ObjectKind::DotNet),
            _ => Err(UnknownObjectKind {
                name: s.to_string(),
            }),
        }
    }
}

impl ObjectKind {
    /// The primary (first-listed) extension kind for this base kind.
    pub fn extension_kind(&self) -> Option<ObjectKind> {
        al_syntax::language_data::object_type_by_keyword(self.al_keyword())?
            .extensions
            .first()
            .and_then(|kw| kw.parse::<ObjectKind>().ok())
    }

    pub fn base_kind(&self) -> Option<ObjectKind> {
        let kw = self.al_keyword();
        al_syntax::language_data::object_types()
            .iter()
            .find(|ot| ot.extensions.iter().any(|e| e.eq_ignore_ascii_case(kw)))
            .and_then(|ot| ot.keyword.parse::<ObjectKind>().ok())
    }

    /// Short alias used in physical file names inside .app packages (e.g., Tab, Pag, Cod).
    pub fn short_name(&self) -> &'static str {
        match self {
            ObjectKind::Table => "Tab",
            ObjectKind::TableExtension => "TableExt",
            ObjectKind::Page => "Pag",
            ObjectKind::PageExtension => "PageExt",
            ObjectKind::Codeunit => "Cod",
            ObjectKind::Report => "Rep",
            ObjectKind::ReportExtension => "ReportExt",
            ObjectKind::XmlPort => "Xml",
            ObjectKind::Query => "Que",
            ObjectKind::Enum => "Enum",
            ObjectKind::EnumExtension => "EnumExt",
            ObjectKind::Interface => "Interface",
            ObjectKind::PermissionSet => "Perm",
            ObjectKind::PermissionSetExtension => "PermExt",
            ObjectKind::Profile => "Prof",
            ObjectKind::PageCustomization => "PageCust",
            ObjectKind::ControlAddIn => "ControlAddIn",
            ObjectKind::Entitlement => "Entitlement",
            ObjectKind::ProfileExtension => "ProfExt",
            ObjectKind::DotNet => "DotNet",
        }
    }

    pub fn is_extension(&self) -> bool {
        self.base_kind().is_some()
    }

    /// Whether AL requires this object kind to declare a numeric object ID.
    ///
    /// Interfaces, profiles, page customizations, control add-ins,
    /// entitlements, profile extensions, and `dotnet` declarations are
    /// name-scoped language objects. They legitimately have no numeric ID and
    /// use `0` in normalized symbol/graph identities. Every other supported
    /// object kind is ID-bearing; a missing ID for one of those is malformed
    /// source rather than an implicit zero.
    pub fn requires_numeric_id(self) -> bool {
        match self {
            ObjectKind::Table
            | ObjectKind::TableExtension
            | ObjectKind::Page
            | ObjectKind::PageExtension
            | ObjectKind::Codeunit
            | ObjectKind::Report
            | ObjectKind::ReportExtension
            | ObjectKind::XmlPort
            | ObjectKind::Query
            | ObjectKind::Enum
            | ObjectKind::EnumExtension
            | ObjectKind::PermissionSet
            | ObjectKind::PermissionSetExtension => true,
            ObjectKind::Interface
            | ObjectKind::Profile
            | ObjectKind::PageCustomization
            | ObjectKind::ControlAddIn
            | ObjectKind::Entitlement
            | ObjectKind::ProfileExtension
            | ObjectKind::DotNet => false,
        }
    }

    /// Normalize the optional ID parsed from an AL source declaration.
    ///
    /// Package symbols always carry an `i32`, but source declarations do not:
    /// seven AL object kinds are legitimately name-scoped. Keeping this rule
    /// here prevents callers from independently treating every missing ID as
    /// zero or truncating an out-of-range `i64`.
    pub fn normalize_declaration_id(self, id: Option<i64>) -> Result<i32, DeclarationIdError> {
        match (self.requires_numeric_id(), id) {
            (true, None) => Err(DeclarationIdError::Missing { kind: self }),
            (true, Some(id)) => {
                i32::try_from(id).map_err(|_| DeclarationIdError::OutOfRange { kind: self, id })
            }
            (false, None) => Ok(0),
            (false, Some(id)) => Err(DeclarationIdError::Unexpected { kind: self, id }),
        }
    }

    /// The lowercase AL keyword used to declare this object kind.
    pub fn al_keyword(&self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::TableExtension => "tableextension",
            ObjectKind::Page => "page",
            ObjectKind::PageExtension => "pageextension",
            ObjectKind::Codeunit => "codeunit",
            ObjectKind::Report => "report",
            ObjectKind::ReportExtension => "reportextension",
            ObjectKind::XmlPort => "xmlport",
            ObjectKind::Query => "query",
            ObjectKind::Enum => "enum",
            ObjectKind::EnumExtension => "enumextension",
            ObjectKind::Interface => "interface",
            ObjectKind::PermissionSet => "permissionset",
            ObjectKind::PermissionSetExtension => "permissionsetextension",
            ObjectKind::Profile => "profile",
            ObjectKind::PageCustomization => "pagecustomization",
            ObjectKind::ControlAddIn => "controladdin",
            ObjectKind::Entitlement => "entitlement",
            ObjectKind::ProfileExtension => "profileextension",
            ObjectKind::DotNet => "dotnet",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodSymbol {
    pub name: String,
    #[serde(default)]
    pub parameters: Vec<ParameterSymbol>,
    #[serde(default)]
    pub return_type: Option<String>,
    #[serde(default)]
    pub attributes: Vec<AttributeSymbol>,
    /// Whether the method is local (not part of public API).
    #[serde(default)]
    pub is_local: bool,
    /// Internal methods remain callable within the app and by its friends.
    #[serde(default)]
    pub is_internal: bool,
    /// Protected procedures are not ordinary instance members, even for a friend.
    #[serde(default)]
    pub is_protected: bool,
}

impl MethodSymbol {
    pub fn obsolete_attribute(&self) -> Option<&AttributeSymbol> {
        self.attributes
            .iter()
            .find(|attribute| attribute.name.eq_ignore_ascii_case("Obsolete"))
    }
}

impl fmt::Display for MethodSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let params: Vec<String> = self.parameters.iter().map(|p| p.to_string()).collect();
        write!(f, "{}({})", self.name, params.join("; "))?;
        if let Some(ref ret) = self.return_type {
            write!(f, ": {}", ret)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterSymbol {
    pub name: String,
    #[serde(default)]
    pub type_name: String,
    #[serde(default)]
    pub is_var: bool,
}

impl fmt::Display for ParameterSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_var {
            write!(f, "var ")?;
        }
        write!(f, "{}: {}", self.name, self.type_name)
    }
}

/// An attribute on a method (e.g., `[EventSubscriber]`, `[IntegrationEvent]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributeSymbol {
    pub name: String,
    #[serde(default)]
    pub arguments: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropertyValue {
    pub name: String,
    #[serde(default)]
    pub value: String,
}

impl PropertyValue {
    /// AL0432 still permits references to a symbol pending removal.
    pub fn is_pending(&self) -> bool {
        is_pending(&self.name, &self.value)
    }

    /// A vacated name may have a replacement in a different extension.
    /// Pending and PendingMove declarations still accept references.
    pub fn is_unavailable(&self) -> bool {
        self.name.eq_ignore_ascii_case("ObsoleteState")
            && al_syntax::binding::ObsoleteState::parse(&self.value)
                .is_some_and(al_syntax::binding::ObsoleteState::is_unavailable)
    }
}

fn is_pending(name: &str, value: &str) -> bool {
    name.eq_ignore_ascii_case("ObsoleteState")
        && al_syntax::binding::ObsoleteState::parse(value)
            == Some(al_syntax::binding::ObsoleteState::Pending)
}

/// One permission-set grant in the normalized `SymbolReference.json` form.
///
/// `permission_object` is Microsoft's object-kind code, `object_id` is the
/// referenced object ID, and `value` is the R/I/M/D/X bitmask. Numeric identity
/// lets baselines and current sources compare grants without depending on
/// localized or renamed display text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSymbol {
    pub permission_object: i32,
    pub object_id: i32,
    pub value: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeySymbol {
    pub name: String,
    pub field_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<PropertyValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariableSymbol {
    pub name: String,
    #[serde(default)]
    pub type_name: String,
    #[serde(default)]
    pub is_protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldSymbol {
    pub id: i32,
    pub name: String,
    #[serde(default)]
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<PropertyValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlSymbol {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub children: Vec<ControlSymbol>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumValueSymbol {
    pub ordinal: i32,
    pub name: String,
    /// Keep the warning flag through enum composition, without retaining
    /// captions and translations from every value in the package.
    #[serde(default)]
    pub is_obsolete: bool,
}

/// Derives `Default` for test construction with struct update syntax:
/// `SymbolEntry { kind: ObjectKind::Page, name: "X".into(), ..Default::default() }`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SymbolEntry {
    pub kind: ObjectKind,
    pub id: i32,
    pub name: String,
    /// `true` for entries fabricated by the loader rather than declared in
    /// AL source — currently the pseudo-enums synthesized from
    /// Option-typed fields/parameters so the type resolver can complete
    /// their members. Synthetic entries are excluded from user-facing
    /// search/browse results (they swamped the real enums with
    /// `id: -1` rows) but remain in the index for type resolution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synthetic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// App id of the extension target, lowercase hex without dashes, when the
    /// package names it (`#<app id>#Name`). Two apps can each declare a table
    /// `Setup`, and the id says which one an extension belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends_app_id: Option<String>,
    /// For codeunits: list of interface names from `implements` clause. Used by go-to-implementation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implements: Vec<String>,
    #[serde(default)]
    pub package: String,
    /// AL namespace this object belongs to (empty if none). Used by namespace-aware code actions.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<MethodSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<ControlSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_values: Vec<EnumValueSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<KeySymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<PropertyValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<PermissionSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<VariableSymbol>,
    /// Tables the data items of a report, report extension or query read, in
    /// document order, nested ones included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_item_tables: Vec<String>,
    /// Only member types that refer to an enum from another app. Keep their
    /// original descriptors so a cached package does not pin a dependency's
    /// namespace, which can change independently of this package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_types: Vec<ExternalMemberType>,
}

impl SymbolEntry {
    /// Platform types such as DataScope are indexed as enums for value
    /// lookup. Just like synthesized Options they have no AL enum object
    /// to reference after the Enum keyword or Enum:: qualifier.
    pub fn is_declared_object(&self) -> bool {
        !self.synthetic && (self.kind != ObjectKind::Enum || self.id != -1)
    }

    /// Bytes owned by this symbol allocation, including the `SymbolEntry`
    /// itself and every string/vector allocation reachable only through it.
    /// Shared-index pointers and hash-table storage are reported separately by
    /// `SymbolIndex::memory_stats`.
    pub fn owned_bytes(&self) -> usize {
        fn strings(strings: &[String]) -> usize {
            strings.iter().map(String::capacity).sum()
        }

        fn properties(values: &[PropertyValue], capacity: usize) -> usize {
            capacity * std::mem::size_of::<PropertyValue>()
                + values
                    .iter()
                    .map(|value| value.name.capacity() + value.value.capacity())
                    .sum::<usize>()
        }

        fn controls(values: &[ControlSymbol], capacity: usize) -> usize {
            capacity * std::mem::size_of::<ControlSymbol>()
                + values
                    .iter()
                    .map(|value| {
                        value.name.capacity()
                            + value.kind.capacity()
                            + controls(&value.children, value.children.capacity())
                    })
                    .sum::<usize>()
        }

        let methods = self.methods.capacity() * std::mem::size_of::<MethodSymbol>()
            + self
                .methods
                .iter()
                .map(|method| {
                    method.name.capacity()
                        + method.return_type.as_ref().map_or(0, String::capacity)
                        + method.parameters.capacity() * std::mem::size_of::<ParameterSymbol>()
                        + method
                            .parameters
                            .iter()
                            .map(|parameter| {
                                parameter.name.capacity() + parameter.type_name.capacity()
                            })
                            .sum::<usize>()
                        + method.attributes.capacity() * std::mem::size_of::<AttributeSymbol>()
                        + method
                            .attributes
                            .iter()
                            .map(|attribute| {
                                attribute.name.capacity()
                                    + attribute.arguments.capacity() * std::mem::size_of::<String>()
                                    + strings(&attribute.arguments)
                            })
                            .sum::<usize>()
                })
                .sum::<usize>();

        let fields = self.fields.capacity() * std::mem::size_of::<FieldSymbol>()
            + self
                .fields
                .iter()
                .map(|field| {
                    field.name.capacity()
                        + field.type_name.capacity()
                        + properties(&field.properties, field.properties.capacity())
                })
                .sum::<usize>();
        let keys = self.keys.capacity() * std::mem::size_of::<KeySymbol>()
            + self
                .keys
                .iter()
                .map(|key| {
                    key.name.capacity()
                        + key.field_names.capacity() * std::mem::size_of::<String>()
                        + strings(&key.field_names)
                        + properties(&key.properties, key.properties.capacity())
                })
                .sum::<usize>();

        std::mem::size_of::<Self>()
            + self.name.capacity()
            + self.extends.as_ref().map_or(0, String::capacity)
            + self.implements.capacity() * std::mem::size_of::<String>()
            + strings(&self.implements)
            + self.package.capacity()
            + self.namespace.capacity()
            + methods
            + fields
            + controls(&self.controls, self.controls.capacity())
            + self.enum_values.capacity() * std::mem::size_of::<EnumValueSymbol>()
            + self
                .enum_values
                .iter()
                .map(|value| value.name.capacity())
                .sum::<usize>()
            + keys
            + properties(&self.properties, self.properties.capacity())
            + self.permissions.capacity() * std::mem::size_of::<PermissionSymbol>()
            + self.external_types.capacity() * std::mem::size_of::<ExternalMemberType>()
            + self
                .external_types
                .iter()
                .map(|t| t.definition.heap_bytes())
                .sum::<usize>()
            + self.variables.capacity() * std::mem::size_of::<VariableSymbol>()
            + self
                .variables
                .iter()
                .map(|variable| variable.name.capacity() + variable.type_name.capacity())
                .sum::<usize>()
            + self.data_item_tables.capacity() * std::mem::size_of::<String>()
            + strings(&self.data_item_tables)
    }
}

#[derive(Debug, Clone)]
pub struct SymbolPackage {
    pub app_id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    /// Root module grants from SymbolReference.json, independent of namespace.
    pub internals_visible_to: Vec<al_types::app_json::InternalsVisibleTo>,
    pub objects: Vec<SymbolEntry>,
    /// Number of objects this package contributed. Survives the
    /// `mem::take(&mut objects)` move into the index — callers reading
    /// `objects.len()` after loading saw 0 for every package (the
    /// `packages` command's OBJECTS column and the daemon's
    /// "loaded symbol packages symbols=0" log line). Synthetic Option
    /// enums are left out, see [`SymbolPackage::declared_object_count`].
    pub object_count: usize,
}

impl SymbolPackage {
    /// Number of objects the package declares: every entry except the
    /// synthetic Option enums the loader adds for type resolution.
    pub fn declared_object_count(objects: &[SymbolEntry]) -> usize {
        objects.iter().filter(|entry| !entry.synthetic).count()
    }

    /// Whether this package satisfies an `app.json` dependency.
    ///
    /// Dependency versions are minimums in AL. Identity is matched by app GUID,
    /// never by a potentially ambiguous filename or display name.
    pub fn satisfies_dependency(&self, dependency: &al_types::AppDependency) -> bool {
        self.app_id.eq_ignore_ascii_case(&dependency.id)
            && version_at_least(&self.version, &dependency.version)
    }
}

/// Compare dotted numeric BC versions, padding omitted trailing components.
/// Non-numeric versions are accepted only when they match exactly ignoring case.
pub fn version_at_least(actual: &str, minimum: &str) -> bool {
    fn components(version: &str) -> Option<Vec<u64>> {
        let parts: Option<Vec<u64>> = version
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect();
        parts.filter(|parts| !parts.is_empty())
    }

    let (Some(mut actual_parts), Some(mut minimum_parts)) =
        (components(actual), components(minimum))
    else {
        return actual.eq_ignore_ascii_case(minimum);
    };
    let width = actual_parts.len().max(minimum_parts.len());
    actual_parts.resize(width, 0);
    minimum_parts.resize(width, 0);
    actual_parts >= minimum_parts
}

/// Serialized via `serde_json::to_value` in daemon responses. `Arc<SymbolEntry>`
/// fields are serializable because the workspace `serde` dependency enables the `rc` feature.
#[derive(Debug, Clone, Serialize)]
pub struct ComposedObject {
    pub base: Arc<SymbolEntry>,
    pub extensions: Vec<Arc<SymbolEntry>>,
    pub all_fields: Vec<FieldSymbol>,
    pub all_methods: Vec<MethodSymbol>,
    pub all_controls: Vec<ControlSymbol>,
    pub all_enum_values: Vec<EnumValueSymbol>,
}

/// Raw shape of SymbolReference.json from Microsoft .app files.
/// Field names match the JSON exactly (PascalCase).
///
/// BC packages since v20+ use nested `Namespaces` to organize symbols.
/// All object types can appear at any level; we flatten recursively.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SymbolReferenceJson {
    #[serde(alias = "InternalsVisibleToModules")]
    pub internals_visible_to: Vec<al_types::app_json::InternalsVisibleTo>,
    /// One namespace path segment for nested namespace containers. The root
    /// document also has a `Name` (the app name), so callers deliberately
    /// ignore this field on the root and consume it only while descending
    /// `Namespaces`.
    #[serde(alias = "Name", default)]
    pub namespace_segment: String,
    #[serde(alias = "Tables")]
    pub tables: Vec<ObjectJson>,
    #[serde(alias = "TableExtensions")]
    pub table_extensions: Vec<ObjectJson>,
    #[serde(alias = "Pages")]
    pub pages: Vec<ObjectJson>,
    #[serde(alias = "PageExtensions")]
    pub page_extensions: Vec<ObjectJson>,
    #[serde(alias = "Codeunits")]
    pub codeunits: Vec<ObjectJson>,
    #[serde(alias = "Reports")]
    pub reports: Vec<ObjectJson>,
    #[serde(alias = "ReportExtensions")]
    pub report_extensions: Vec<ObjectJson>,
    #[serde(alias = "XmlPorts")]
    pub xml_ports: Vec<ObjectJson>,
    #[serde(alias = "Queries")]
    pub queries: Vec<ObjectJson>,
    // BC uses "EnumTypes" in JSON, older packages may use "Enums"
    #[serde(alias = "EnumTypes", alias = "Enums")]
    pub enums: Vec<ObjectJson>,
    #[serde(alias = "EnumExtensionTypes", alias = "EnumExtensions")]
    pub enum_extensions: Vec<ObjectJson>,
    #[serde(alias = "Interfaces")]
    pub interfaces: Vec<ObjectJson>,
    #[serde(alias = "PermissionSets")]
    pub permission_sets: Vec<ObjectJson>,
    #[serde(alias = "PermissionSetExtensions")]
    pub permission_set_extensions: Vec<ObjectJson>,
    #[serde(alias = "Profiles")]
    pub profiles: Vec<ObjectJson>,
    #[serde(alias = "PageCustomizations")]
    pub page_customizations: Vec<ObjectJson>,
    #[serde(alias = "ProfileExtensions")]
    pub profile_extensions: Vec<ObjectJson>,
    #[serde(alias = "ControlAddIns")]
    pub control_add_ins: Vec<ObjectJson>,
    #[serde(alias = "Entitlements")]
    pub entitlements: Vec<ObjectJson>,
    /// Nested namespace containers — objects within are flattened during conversion.
    #[serde(alias = "Namespaces")]
    pub namespaces: Vec<SymbolReferenceJson>,
}

/// Raw JSON shape of a single object in SymbolReference.json.
#[derive(Debug, Deserialize)]
pub(crate) struct ObjectJson {
    #[serde(alias = "Id", default)]
    pub id: i32,
    #[serde(alias = "Name", default)]
    pub name: String,
    /// The extended object. Microsoft's packages and alc write it as
    /// `TargetObject` (`Target` on report extensions); `ExtendsObjectName` is
    /// the older spelling. A target in another app carries that app's id:
    /// `#63ca2fa44f034f2ba480172fef340d3f#Feature To Update`.
    #[serde(
        alias = "TargetObject",
        alias = "Target",
        alias = "ExtendsObjectName",
        default
    )]
    pub extends: Option<String>,
    /// Interface names from `implements` clause (codeunits only).
    #[serde(alias = "Implements", alias = "ImplementedInterfaces", default)]
    pub implements: Vec<String>,
    #[serde(alias = "Methods", default)]
    pub methods: Vec<MethodJson>,
    #[serde(alias = "Fields", default)]
    pub fields: Vec<FieldJson>,
    #[serde(alias = "Controls", default)]
    pub controls: Vec<ControlJson>,
    #[serde(alias = "EnumValues", alias = "Values", default)]
    pub enum_values: Vec<EnumValueJson>,
    #[serde(alias = "Keys", default)]
    pub keys: Vec<KeyJson>,
    #[serde(alias = "Properties", default)]
    pub properties: Vec<PropertyJson>,
    #[serde(alias = "Permissions", default)]
    pub permissions: Vec<PermissionJson>,
    #[serde(alias = "Variables", default)]
    pub variables: Vec<VariableJson>,
    /// A report lists its data items under `DataItems`, a query under `Elements`.
    #[serde(alias = "DataItems", alias = "Elements", default)]
    pub data_items: Vec<DataItemJson>,
}

#[derive(Debug, Deserialize)]
pub struct DataItemJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "RelatedTable", default)]
    pub related_table: String,
    #[serde(alias = "DataItems", default)]
    pub data_items: Vec<DataItemJson>,
}

impl DataItemJson {
    /// The declaring module (when qualified) and the AL table name.
    pub fn table_reference(&self) -> (Option<String>, &str) {
        (
            target_app_id(&self.related_table),
            without_target_app_id(&self.related_table),
        )
    }

    fn collect_tables(self, tables: &mut Vec<String>) {
        if !self.related_table.is_empty() {
            tables.push(strip_target_app_id(self.related_table));
        }
        for nested in self.data_items {
            nested.collect_tables(tables);
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct PermissionJson {
    #[serde(alias = "PermissionObject", default)]
    pub permission_object: i32,
    #[serde(alias = "Id", default)]
    pub object_id: i32,
    #[serde(alias = "Value", default)]
    pub value: i32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MethodJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Parameters", default)]
    pub parameters: Vec<ParameterJson>,
    #[serde(alias = "ReturnType", alias = "ReturnTypeDefinition", default)]
    pub return_type: Option<TypeDefJson>,
    #[serde(alias = "Attributes", default)]
    pub attributes: Vec<AttributeJson>,
    #[serde(alias = "IsLocal", default)]
    pub is_local: bool,
    #[serde(alias = "IsInternal", default)]
    pub is_internal: bool,
    #[serde(alias = "IsProtected", default)]
    pub is_protected: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ParameterJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "TypeDefinition", default)]
    pub type_definition: Option<TypeDefJson>,
    #[serde(alias = "IsVar", default)]
    pub is_var: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalMemberType {
    pub(crate) member: MemberType,
    pub(crate) definition: TypeDefJson,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) enum MemberType {
    Field(usize),
    Parameter(usize, usize),
    Return(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TypeDefJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Subtype", default)]
    pub subtype: Option<SubtypeJson>,
    #[serde(alias = "ArrayDimensions", default)]
    pub array_dimensions: Box<[u32]>,
    #[serde(alias = "TypeArguments", default)]
    pub type_arguments: Box<[TypeDefJson]>,
    /// For Option-typed system enums: the list of valid option values.
    #[serde(alias = "OptionMembers", default)]
    pub option_members: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SubtypeJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Id", default)]
    pub id: Option<i32>,
    #[serde(alias = "ModuleId", default)]
    pub module_id: Option<String>,
}

/// SymbolReference stores the namespace on the enum declaration, not its
/// uses. Match both ID and decoded name before writing a qualified type.
type EnumOwners = std::collections::HashMap<i32, (String, String)>;
type EnumNamespace<'a> = dyn Fn(&SubtypeJson) -> Option<std::borrow::Cow<'a, str>> + 'a;
pub(crate) struct DeclaredType<'a>(pub &'a TypeDefJson, pub &'a EnumNamespace<'a>);

impl TypeDefJson {
    /// SymbolReference splits AL types across several properties. Reuse
    /// the name allocation for the common case of a plain scalar.
    fn into_full_type(self, owners: &EnumOwners) -> String {
        if self.subtype.is_none()
            && self.array_dimensions.is_empty()
            && self.type_arguments.is_empty()
            && self.option_members.is_empty()
        {
            return self.name;
        }
        DeclaredType(&self, &|sub| {
            if sub.module_id.is_some() {
                return None;
            }
            owners
                .get(&sub.id?)
                .filter(|(name, _)| name.is_identifier(&sub.name))
                .map(|(_, namespace)| std::borrow::Cow::Borrowed(namespace.as_str()))
        })
        .to_string()
    }

    fn references_external_enum(&self) -> bool {
        (self.name.eq_ignore_ascii_case("Enum")
            && self
                .subtype
                .as_ref()
                .is_some_and(|s| s.module_id.is_some() && s.id.is_some()))
            || self
                .type_arguments
                .iter()
                .any(Self::references_external_enum)
    }

    fn heap_bytes(&self) -> usize {
        self.name.capacity()
            + self.subtype.as_ref().map_or(0, |s| {
                s.name.capacity() + s.module_id.as_ref().map_or(0, String::capacity)
            })
            + std::mem::size_of_val(&*self.array_dimensions)
            + std::mem::size_of_val(&*self.type_arguments)
            + self
                .type_arguments
                .iter()
                .map(Self::heap_bytes)
                .sum::<usize>()
            + self.option_members.capacity() * std::mem::size_of::<String>()
            + self
                .option_members
                .iter()
                .map(String::capacity)
                .sum::<usize>()
    }
}

impl fmt::Display for DeclaredType<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(ty, namespace_for) = *self;
        if let Some((first, rest)) = ty.array_dimensions.split_first() {
            write!(f, "array[{first}")?;
            for dimension in rest {
                write!(f, ",{dimension}")?;
            }
            f.write_str("] of ")?;
        }
        f.write_str(&ty.name)?;
        // An Option belongs to the declaration, not to a shared type named
        // after the field. Keep its ordinals and the spelling of each member
        // in the AL type text consumed by the resolver.
        if ty.name.eq_ignore_ascii_case("Option") {
            for (index, member) in ty.option_members.iter().enumerate() {
                f.write_str(if index == 0 { " " } else { "," })?;
                if !member.is_empty() {
                    write!(f, "\"{}\"", member.replace('"', "\"\""))?;
                }
            }
        }
        if let Some(sub) = ty.subtype.as_ref().filter(|s| !s.name.is_empty()) {
            if let Some(owner) = ty
                .name
                .eq_ignore_ascii_case("Enum")
                .then(|| namespace_for(sub))
                .flatten()
            {
                write!(f, " {owner}.\"{}\"", sub.name.replace('"', "\"\""))?;
            } else if sub.name.contains('"') {
                write!(f, " \"{}\"", sub.name.replace('"', "\"\""))?;
            } else {
                write!(f, " \"{}\"", sub.name)?;
            }
        }
        if let Some((first, rest)) = ty.type_arguments.split_first() {
            write!(f, " of [{}", DeclaredType(first, namespace_for))?;
            for argument in rest {
                write!(f, ", {}", DeclaredType(argument, namespace_for))?;
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct AttributeJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Arguments", default)]
    pub arguments: Vec<AttributeArgJson>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AttributeArgJson {
    #[serde(alias = "Value", default)]
    pub value: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FieldJson {
    #[serde(alias = "Id", default)]
    pub id: i32,
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "TypeDefinition", default)]
    pub type_definition: Option<TypeDefJson>,
    #[serde(alias = "Properties", default)]
    pub properties: Vec<PropertyJson>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PropertyJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Value", default)]
    pub value: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KeyJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "FieldNames", default)]
    pub field_names: Vec<String>,
    #[serde(alias = "Properties", default)]
    pub properties: Vec<PropertyJson>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct VariableJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "TypeDefinition", default)]
    pub type_definition: Option<TypeDefJson>,
    #[serde(alias = "Protected", default)]
    pub protected: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ControlJson {
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(
        alias = "Kind",
        alias = "ControlKind",
        default,
        deserialize_with = "deserialize_string_or_int"
    )]
    pub kind: String,
    #[serde(alias = "Controls", alias = "Children", default)]
    pub children: Vec<ControlJson>,
}

/// Deserialize a field that can be either a string or an integer.
/// BC SymbolReference.json uses integers for control kinds in newer versions.
fn deserialize_string_or_int<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StringOrInt;

    impl<'de> serde::de::Visitor<'de> for StringOrInt {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a string or integer")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<String, E> {
            Ok(v)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<String, E> {
            Ok(v.to_string())
        }
    }

    deserializer.deserialize_any(StringOrInt)
}

#[derive(Debug, Deserialize)]
pub(crate) struct EnumValueJson {
    #[serde(alias = "Ordinal", alias = "Value", default)]
    pub ordinal: i32,
    #[serde(alias = "Name", default)]
    pub name: String,
    #[serde(alias = "Properties", default)]
    pub properties: Vec<PropertyJson>,
}

impl SymbolReferenceJson {
    pub fn into_entries(self, package_name: &str) -> Vec<SymbolEntry> {
        self.into_entries_with_reports(package_name, |_, _| {})
    }

    pub(crate) fn into_entries_with_reports(
        self,
        package_name: &str,
        mut visit: impl FnMut(&str, &[DataItemJson]),
    ) -> Vec<SymbolEntry> {
        let mut entries = Vec::new();
        // Option-enum candidates and real enum names are accumulated across
        // *all* namespace levels: synthetic pseudo-enums must be suppressed by
        // a real enum declared in any namespace, and same-named Option fields
        // from different objects must collapse into one deterministic entry
        // instead of several arbitrary same-named ones.
        let mut option_enums: std::collections::HashMap<(ObjectKind, String, String), Vec<String>> =
            std::collections::HashMap::new();
        let mut existing_enum_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Flatten once, preserving the existing depth-first order. A field in
        // the first namespace can reference an enum in the last namespace.
        // The root Name belongs to the package, not to an AL namespace.
        let mut levels = Vec::new();
        let mut owners = EnumOwners::new();
        let mut stack = vec![(String::new(), self)];
        while let Some((namespace, mut current)) = stack.pop() {
            if !namespace.is_empty() {
                for en in &current.enums {
                    if en.id > 0 {
                        owners.insert(en.id, (en.name.clone(), namespace.clone()));
                    }
                }
            }
            for child in std::mem::take(&mut current.namespaces) {
                let mut path = namespace.clone();
                if !child.namespace_segment.is_empty() {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(&child.namespace_segment);
                }
                stack.push((path, child));
            }
            levels.push((namespace, current));
        }

        for (namespace, current) in levels {
            for report in &current.reports {
                visit(&report.name, &report.data_items);
            }
            current.collect_entries_at_level(
                package_name,
                &namespace,
                &owners,
                &mut entries,
                &mut option_enums,
                &mut existing_enum_names,
            );
        }

        entries.extend(synthesize_option_enums(
            package_name,
            option_enums,
            &existing_enum_names,
        ));
        entries
    }

    /// Collect entries from this level only (namespaces field must be empty).
    ///
    /// Option-enum candidates and real enum names are pushed into the shared
    /// package-level accumulators; synthetic entries are emitted once, at the
    /// end of [`Self::into_entries`].
    fn collect_entries_at_level(
        self,
        package_name: &str,
        namespace: &str,
        owners: &EnumOwners,
        entries: &mut Vec<SymbolEntry>,
        option_enums: &mut std::collections::HashMap<(ObjectKind, String, String), Vec<String>>,
        existing_enum_names: &mut std::collections::HashSet<String>,
    ) {
        let pkg = package_name.to_string();

        let collections: Vec<(ObjectKind, Vec<ObjectJson>)> = vec![
            (ObjectKind::Table, self.tables),
            (ObjectKind::TableExtension, self.table_extensions),
            (ObjectKind::Page, self.pages),
            (ObjectKind::PageExtension, self.page_extensions),
            (ObjectKind::Codeunit, self.codeunits),
            (ObjectKind::Report, self.reports),
            (ObjectKind::ReportExtension, self.report_extensions),
            (ObjectKind::XmlPort, self.xml_ports),
            (ObjectKind::Query, self.queries),
            (ObjectKind::Enum, self.enums),
            (ObjectKind::EnumExtension, self.enum_extensions),
            (ObjectKind::Interface, self.interfaces),
            (ObjectKind::PermissionSet, self.permission_sets),
            (
                ObjectKind::PermissionSetExtension,
                self.permission_set_extensions,
            ),
            (ObjectKind::Profile, self.profiles),
            (ObjectKind::PageCustomization, self.page_customizations),
            (ObjectKind::ProfileExtension, self.profile_extensions),
            (ObjectKind::ControlAddIn, self.control_add_ins),
            (ObjectKind::Entitlement, self.entitlements),
        ];

        // Key: (object_kind, object_name, field_or_param_name) — prevents cross-object
        // collisions where two unrelated objects share the same field/parameter name but
        // have different OptionMembers; the final merge in `synthesize_option_enums`
        // combines same-named candidates deterministically.
        for (kind, objects) in &collections {
            if matches!(kind, ObjectKind::Enum | ObjectKind::EnumExtension) {
                for obj in objects {
                    existing_enum_names.insert(obj.name.identifier_key());
                }
            }
            for obj in objects {
                for method in &obj.methods {
                    for param in &method.parameters {
                        if let Some(td) = &param.type_definition {
                            if td.name.eq_ignore_ascii_case("Option")
                                && !td.option_members.is_empty()
                            {
                                let key = (*kind, obj.name.clone(), param.name.clone());
                                let existing = option_enums.entry(key).or_default();
                                if td.option_members.len() > existing.len() {
                                    *existing = td.option_members.clone();
                                }
                            }
                        }
                    }
                }
                for field in &obj.fields {
                    if let Some(td) = &field.type_definition {
                        if td.name.eq_ignore_ascii_case("Option") && !td.option_members.is_empty() {
                            let key = (*kind, obj.name.clone(), field.name.clone());
                            let existing = option_enums.entry(key).or_default();
                            if td.option_members.len() > existing.len() {
                                *existing = td.option_members.clone();
                            }
                        }
                    }
                }
            }
        }

        for (kind, objects) in collections {
            for obj in objects {
                entries.push(obj.into_entry(kind, &pkg, namespace, owners));
            }
        }
    }
}

/// Turn Option-typed field/parameter candidates into synthetic pseudo-enum
/// entries, one per `(object_kind, object_name, field_name)` candidate.
///
/// Same-named candidates from different objects deliberately stay separate
/// entries (they are distinct Option types in AL, and the symbols corpus
/// contract requires every object's member set to remain visible under the
/// shared name) — `get_by_name` returns all of them, and it is the
/// caller's/resolver's job to pick contextually. Iteration over a sorted key
/// list keeps the output deterministic. A real enum of the same name declared
/// anywhere in the package suppresses the synthetics.
fn synthesize_option_enums(
    package_name: &str,
    option_enums: std::collections::HashMap<(ObjectKind, String, String), Vec<String>>,
    existing_enum_names: &std::collections::HashSet<String>,
) -> Vec<SymbolEntry> {
    let mut sorted: Vec<((ObjectKind, String, String), Vec<String>)> =
        option_enums.into_iter().collect();
    sorted.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    let mut entries = Vec::new();
    for ((_obj_kind, _obj_name, field_name), members) in sorted {
        if existing_enum_names.contains(&field_name.identifier_key()) {
            continue;
        }
        // Positional ordinals: empty Option members consume an ordinal slot
        // in AL but produce no value.
        let enum_values: Vec<EnumValueSymbol> = members
            .iter()
            .enumerate()
            .filter(|(_, member)| !member.is_empty())
            .map(|(i, member)| EnumValueSymbol {
                is_obsolete: false,
                ordinal: i as i32,
                name: member.clone(),
            })
            .collect();
        if enum_values.is_empty() {
            continue;
        }
        entries.push(SymbolEntry {
            kind: ObjectKind::Enum,
            id: -1,
            // Fabricated from an Option-typed field/parameter so the
            // type resolver can complete its members — not a real AL
            // enum object. Hidden from search and browse results.
            synthetic: true,
            name: field_name,
            package: package_name.to_string(),
            enum_values,
            ..Default::default()
        });
    }
    entries
}

/// The app id of `#<app id without dashes>#Name`, lowercase.
fn target_app_id(target: &str) -> Option<String> {
    target
        .strip_prefix('#')
        .and_then(|rest| rest.split_once('#'))
        .filter(|(app_id, _)| app_id.len() == 32 && app_id.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|(app_id, _)| app_id.to_ascii_lowercase())
}

/// `#<app id without dashes>#Name` → `Name`: the form a package gives an
/// extension target that lives in another app.
fn strip_target_app_id(target: String) -> String {
    without_target_app_id(&target).to_string()
}

pub(crate) fn without_target_app_id(target: &str) -> &str {
    target
        .strip_prefix('#')
        .and_then(|rest| rest.split_once('#'))
        .filter(|(app_id, _)| app_id.len() == 32 && app_id.chars().all(|c| c.is_ascii_hexdigit()))
        .map_or(target, |(_, name)| name)
}

impl ObjectJson {
    fn external_types(&self) -> Vec<ExternalMemberType> {
        let mut types = Vec::new();
        let mut record = |member, ty: &Option<TypeDefJson>| {
            if let Some(definition) = ty.as_ref().filter(|t| t.references_external_enum()) {
                types.push(ExternalMemberType {
                    member,
                    definition: definition.clone(),
                });
            }
        };
        for (i, field) in self.fields.iter().enumerate() {
            record(MemberType::Field(i), &field.type_definition);
        }
        for (i, method) in self.methods.iter().enumerate() {
            record(MemberType::Return(i), &method.return_type);
            for (j, parameter) in method.parameters.iter().enumerate() {
                record(MemberType::Parameter(i, j), &parameter.type_definition);
            }
        }
        types
    }

    fn into_entry(
        self,
        kind: ObjectKind,
        package: &str,
        namespace: &str,
        owners: &EnumOwners,
    ) -> SymbolEntry {
        let external_types = self.external_types();
        let mut data_item_tables = Vec::new();
        for item in self.data_items {
            item.collect_tables(&mut data_item_tables);
        }
        SymbolEntry {
            kind,
            id: self.id,
            synthetic: false,
            name: self.name,
            extends_app_id: self.extends.as_deref().and_then(target_app_id),
            extends: self.extends.map(strip_target_app_id),
            package: package.to_string(),
            methods: self
                .methods
                .into_iter()
                .map(|m| m.into_method(owners))
                .collect(),
            fields: self
                .fields
                .into_iter()
                .map(|f| f.into_field(owners))
                .collect(),
            controls: self
                .controls
                .into_iter()
                .map(|c| c.into_control())
                .collect(),
            enum_values: self
                .enum_values
                .into_iter()
                .map(|v| v.into_value())
                .collect(),
            keys: self.keys.into_iter().map(|k| k.into_key()).collect(),
            properties: self
                .properties
                .into_iter()
                .map(|p| PropertyValue {
                    name: p.name,
                    value: p.value,
                })
                .collect(),
            permissions: self
                .permissions
                .into_iter()
                .map(|permission| PermissionSymbol {
                    permission_object: permission.permission_object,
                    object_id: permission.object_id,
                    value: permission.value,
                })
                .collect(),
            variables: self
                .variables
                .into_iter()
                .map(|v| v.into_var(owners))
                .collect(),
            implements: self.implements,
            namespace: namespace.to_string(),
            data_item_tables,
            external_types,
        }
    }
}

impl MethodJson {
    fn into_method(self, owners: &EnumOwners) -> MethodSymbol {
        MethodSymbol {
            name: self.name,
            parameters: self
                .parameters
                .into_iter()
                .map(|p| p.into_param(owners))
                .collect(),
            return_type: self.return_type.map(|t| t.into_full_type(owners)),
            attributes: self.attributes.into_iter().map(|a| a.into_attr()).collect(),
            is_local: self.is_local,
            is_internal: self.is_internal,
            is_protected: self.is_protected,
        }
    }
}

impl ParameterJson {
    fn into_param(self, owners: &EnumOwners) -> ParameterSymbol {
        ParameterSymbol {
            name: self.name,
            type_name: self
                .type_definition
                .map(|t| t.into_full_type(owners))
                .unwrap_or_default(),
            is_var: self.is_var,
        }
    }
}

impl AttributeJson {
    fn into_attr(self) -> AttributeSymbol {
        AttributeSymbol {
            name: self.name,
            arguments: self.arguments.into_iter().map(|a| a.value).collect(),
        }
    }
}

impl FieldJson {
    fn into_field(self, owners: &EnumOwners) -> FieldSymbol {
        FieldSymbol {
            id: self.id,
            name: self.name,
            type_name: self
                .type_definition
                .map(|t| t.into_full_type(owners))
                .unwrap_or_default(),
            properties: self
                .properties
                .into_iter()
                .map(|p| PropertyValue {
                    name: p.name,
                    value: p.value,
                })
                .collect(),
        }
    }
}

impl KeyJson {
    fn into_key(self) -> KeySymbol {
        KeySymbol {
            name: self.name,
            field_names: self.field_names,
            properties: self
                .properties
                .into_iter()
                .map(|p| PropertyValue {
                    name: p.name,
                    value: p.value,
                })
                .collect(),
        }
    }
}

impl VariableJson {
    fn into_var(self, owners: &EnumOwners) -> VariableSymbol {
        VariableSymbol {
            name: self.name,
            type_name: self
                .type_definition
                .map(|t| t.into_full_type(owners))
                .unwrap_or_default(),
            is_protected: self.protected,
        }
    }
}

impl ControlJson {
    fn into_control(self) -> ControlSymbol {
        ControlSymbol {
            name: self.name,
            kind: self.kind,
            children: self
                .children
                .into_iter()
                .map(|c| c.into_control())
                .collect(),
        }
    }
}

impl EnumValueJson {
    fn into_value(self) -> EnumValueSymbol {
        EnumValueSymbol {
            ordinal: self.ordinal,
            name: self.name,
            is_obsolete: self
                .properties
                .iter()
                .any(|p| is_pending(&p.name, &p.value)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_visibility_survives_package_and_cache_deserialization() {
        let json = r#"{"Codeunits":[{"Name":"Batch","Methods":[
            {"Name":"Hidden","IsInternal":true,"Id":-184629189},
            {"Name":"Public"},
            {"Name":"Local","IsLocal":true,"IsInternal":false}
        ]}]}"#;
        let entries = serde_json::from_str::<SymbolReferenceJson>(json)
            .unwrap()
            .into_entries("App");
        let cached = serde_json::to_vec(&entries[0]).unwrap();
        let restored: SymbolEntry = serde_json::from_slice(&cached).unwrap();
        for entry in [&entries[0], &restored] {
            let methods = &entry.methods;
            assert_eq!(methods.len(), 3);
            assert!(methods[0].is_internal && !methods[0].is_local);
            assert!(!methods[1].is_internal && !methods[1].is_local);
            assert!(!methods[2].is_internal && methods[2].is_local);
        }
    }

    #[test]
    fn report_and_query_data_items_keep_their_tables() {
        let json = r##"{
            "Reports": [{"Id": 205, "Name": "Order Confirmation", "DataItems": [
                {"Name": "Header", "RelatedTable": "Sales Header", "DataItems": [
                    {"Name": "Line", "RelatedTable": "#8874ed3a064342479ced7a7002f7135d#Integer"}
                ]}
            ]}],
            "Queries": [{"Id": 100, "Name": "Top Customer", "Elements": [
                {"Name": "Customer", "RelatedTable": "Customer", "Columns": []}
            ]}]
        }"##;

        let entries = serde_json::from_str::<SymbolReferenceJson>(json)
            .unwrap()
            .into_entries("Base Application");

        let tables = |name: &str| {
            let entry = entries.iter().find(|entry| entry.name == name).unwrap();
            entry.data_item_tables.clone()
        };
        assert_eq!(tables("Order Confirmation"), ["Sales Header", "Integer"]);
        assert_eq!(tables("Top Customer"), ["Customer"]);
    }

    #[test]
    fn an_unknown_kind_string_comes_back_typed_and_named() {
        let error = "notanobjectkind"
            .parse::<ObjectKind>()
            .expect_err("unknown kind must not parse");
        assert_eq!(error.name, "notanobjectkind");
        let message = error.to_string();
        assert!(message.contains("notanobjectkind"), "{message}");
        // The valid-kind list comes from object_types.json, not a second list
        // kept by hand here.
        for keyword in ["table", "codeunit", "permissionset"] {
            assert!(message.contains(keyword), "{message}");
        }
    }

    /// `ObjectKind` must cover every object type the grammar's
    /// LanguageData JSON declares — Microsoft adds object types per BC
    /// release, and a missing variant silently drops those objects from the
    /// symbol model; the language-data files are the source of truth this enum
    /// must track.
    #[test]
    fn object_kind_covers_every_language_data_object_type() {
        let types = al_syntax::language_data::object_types();
        assert!(
            !types.is_empty(),
            "LanguageData object types must load (tree-sitter-al/data)"
        );
        for ot in types {
            // `value` is a grammar parsing artifact (enum `value(N; X)`
            // members), not a declarable AL object — exempt it.
            if ot.keyword == "value" {
                continue;
            }
            assert!(
                ot.keyword.parse::<ObjectKind>().is_ok(),
                "ObjectKind is missing the '{}' object type declared in \
                 LanguageData — add a variant (and from_str/al_keyword arms)",
                ot.keyword
            );
        }
    }

    #[test]
    fn compiled_enum_ids_bind_across_namespaces_before_types_become_text() {
        // A consumer can import another StageKind from a different app. Its
        // using directives cannot change the type of our published field.
        let json = r#"{
            "Namespaces":[
                {"Name":"Warehouse","Namespaces":[{"Name":"Logistics","EnumTypes":[
                    {"Id":50156,"Name":"StageKind"}
                ]}]},
                {"Name":"Shipping","EnumTypes":[{"Id":50157,"Name":"Warehouse.StageKind"}],
                 "Tables":[{"Id":50158,"Name":"Stock Line","Fields":[
                    {"Name":"Stage","TypeDefinition":{"Name":"Enum","Subtype":{"Name":"StageKind","Id":50156}}},
                    {"Name":"LocalStage","TypeDefinition":{"Name":"Enum","Subtype":{"Name":"Warehouse.StageKind","Id":50157}}},
                    {"Name":"Other","TypeDefinition":{"Name":"Enum","Subtype":{"Name":"StageKind","Id":50678}}},
                    {"Name":"Different","TypeDefinition":{"Name":"Enum","Subtype":{"Name":"Different","Id":50156}}},
                    {"Name":"Code","TypeDefinition":{"Name":"Record","Subtype":{"Name":"StageKind","Id":50156}}}
                 ],"Methods":[{"Name":"Review","Parameters":[
                    {"Name":"Stages","TypeDefinition":{"Name":"List","TypeArguments":[
                       {"Name":"Enum","Subtype":{"Name":"StageKind","Id":50156}}]}}
                 ],"ReturnTypeDefinition":{"Name":"Enum","Subtype":{"Name":"StageKind","Id":50156}}}]}]}
            ]
        }"#;
        let entries = serde_json::from_str::<SymbolReferenceJson>(json)
            .unwrap()
            .into_entries("App");
        let table = entries
            .iter()
            .find(|e| e.kind == ObjectKind::Table)
            .unwrap();
        let fields = table
            .fields
            .iter()
            .map(|f| f.type_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            fields,
            [
                r#"Enum Warehouse.Logistics."StageKind""#,
                r#"Enum Shipping."Warehouse.StageKind""#,
                r#"Enum "StageKind""#,
                r#"Enum "Different""#,
                r#"Record "StageKind""#,
            ]
        );
        let review = &table.methods[0];
        assert_eq!(
            review.parameters[0].type_name,
            r#"List of [Enum Warehouse.Logistics."StageKind"]"#
        );
        assert_eq!(review.return_type.as_deref(), Some(fields[0]));
    }

    #[test]
    fn compiled_types_keep_array_rank_and_nested_collection_arguments() {
        // The compiler stores the element name separately from the rank and
        // arguments. Both spellings of the result property occur in packages.
        let json = r#"{"Codeunits":[{
            "Id":50100, "Name":"Dispatch",
            "Variables":[{"Name":"Rows","TypeDefinition":{
                "Name":"Record", "Subtype":{"Name":"Posted \"Order\""}, "ArrayDimensions":[5]}}],
            "Methods":[
                {"Name":"ReadGrid", "Parameters":[
                    {"Name":"Entries","IsVar":true,
                     "TypeDefinition":{"Name":"Boolean","ArrayDimensions":[2]}},
                    {"Name":"Data","TypeDefinition":{"Name":"Dictionary","TypeArguments":[
                        {"Name":"Text"},{"Name":"List","TypeArguments":[{"Name":"Date"}]}
                    ]}}
                ],"ReturnTypeDefinition":{"Name":"Code[20]","ArrayDimensions":[2,3]}},
                {"Name":"ReadTags","ReturnType":{"Name":"List","TypeArguments":[{"Name":"Text"}]}}
            ]
        }]}"#;
        let symbols: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = symbols.into_entries("Dispatch");
        let codeunit = &entries[0];
        assert_eq!(
            codeunit.variables[0].type_name,
            r#"array[5] of Record "Posted ""Order""""#
        );
        assert_eq!(
            codeunit.methods[0].to_string(),
            "ReadGrid(var Entries: array[2] of Boolean; Data: Dictionary of [Text, List of [Date]]): array[2,3] of Code[20]"
        );
        assert_eq!(
            codeunit.methods[1].to_string(),
            "ReadTags(): List of [Text]"
        );
    }

    #[test]
    fn deserialize_symbol_reference_json() {
        let json = r#"{
            "Tables": [
                {
                    "Id": 50100,
                    "Name": "My Table",
                    "Fields": [
                        { "Id": 1, "Name": "No.", "TypeDefinition": { "Name": "Code" } },
                        { "Id": 2, "Name": "Description", "TypeDefinition": { "Name": "Text" } }
                    ],
                    "Methods": [
                        {
                            "Name": "DoSomething",
                            "Parameters": [
                                { "Name": "Input", "TypeDefinition": { "Name": "Text" }, "IsVar": false }
                            ],
                            "ReturnType": { "Name": "Boolean" },
                            "Attributes": [],
                            "IsLocal": false
                        }
                    ]
                }
            ],
            "Pages": [
                { "Id": 50100, "Name": "My Page", "Controls": [
                    { "Name": "ContentArea", "Kind": "Area", "Controls": [
                        { "Name": "Group", "Kind": "Group", "Controls": [] }
                    ]}
                ]}
            ],
            "Codeunits": [
                {
                    "Id": 50100,
                    "Name": "My Codeunit",
                    "Methods": [
                        {
                            "Name": "OnRun",
                            "Parameters": [],
                            "Attributes": [
                                { "Name": "IntegrationEvent", "Arguments": [
                                    { "Value": "false" }, { "Value": "false" }
                                ]}
                            ],
                            "IsLocal": false
                        }
                    ]
                }
            ],
            "Enums": [
                {
                    "Id": 50100,
                    "Name": "My Enum",
                    "Values": [
                        { "Ordinal": 0, "Name": "None" },
                        { "Ordinal": 1, "Name": "Option1" }
                    ]
                }
            ],
            "TableExtensions": [
                {
                    "Id": 50100,
                    "Name": "My Table Ext",
                    "ExtendsObjectName": "My Table",
                    "Fields": [
                        { "Id": 50100, "Name": "Custom Field", "TypeDefinition": { "Name": "Boolean" } }
                    ]
                }
            ]
        }"#;

        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("TestPackage");

        assert_eq!(entries.len(), 5);

        let table = entries
            .iter()
            .find(|e| e.kind == ObjectKind::Table)
            .unwrap();
        assert_eq!(table.id, 50100);
        assert_eq!(table.name, "My Table");
        assert_eq!(table.fields.len(), 2);
        assert_eq!(table.methods.len(), 1);
        assert_eq!(table.methods[0].name, "DoSomething");
        assert_eq!(table.methods[0].parameters.len(), 1);
        assert_eq!(table.methods[0].return_type.as_deref(), Some("Boolean"));

        let page = entries.iter().find(|e| e.kind == ObjectKind::Page).unwrap();
        assert_eq!(page.controls.len(), 1);
        assert_eq!(page.controls[0].children.len(), 1);

        let cu = entries
            .iter()
            .find(|e| e.kind == ObjectKind::Codeunit)
            .unwrap();
        assert_eq!(cu.methods[0].attributes.len(), 1);
        assert_eq!(cu.methods[0].attributes[0].name, "IntegrationEvent");
        assert_eq!(cu.methods[0].attributes[0].arguments.len(), 2);

        let en = entries.iter().find(|e| e.kind == ObjectKind::Enum).unwrap();
        assert_eq!(en.enum_values.len(), 2);

        let ext = entries
            .iter()
            .find(|e| e.kind == ObjectKind::TableExtension)
            .unwrap();
        assert_eq!(ext.extends.as_deref(), Some("My Table"));
        assert_eq!(ext.fields.len(), 1);
    }

    #[test]
    fn empty_symbol_reference_deserializes() {
        let json = "{}";
        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("Empty");
        assert!(entries.is_empty());
    }

    #[test]
    fn object_kind_extension_relationships() {
        assert_eq!(
            ObjectKind::Table.extension_kind(),
            Some(ObjectKind::TableExtension)
        );
        assert_eq!(
            ObjectKind::TableExtension.base_kind(),
            Some(ObjectKind::Table)
        );
        assert!(ObjectKind::Codeunit.extension_kind().is_none());
        assert!(ObjectKind::TableExtension.is_extension());
        assert!(!ObjectKind::Table.is_extension());
    }

    #[test]
    fn test_object_kind_display() {
        assert_eq!(ObjectKind::Table.to_string(), "Table");
        assert_eq!(ObjectKind::Codeunit.to_string(), "Codeunit");
        assert_eq!(ObjectKind::PageExtension.to_string(), "PageExtension");
        assert_eq!(ObjectKind::XmlPort.to_string(), "XmlPort");
        assert_eq!(
            ObjectKind::PermissionSetExtension.to_string(),
            "PermissionSetExtension"
        );
        assert_eq!(ObjectKind::Entitlement.to_string(), "Entitlement");
    }

    #[test]
    fn test_symbol_entry_default_fields() {
        let entry = SymbolEntry {
            synthetic: false,
            kind: ObjectKind::Table,
            id: 1,
            name: "Test".to_string(),
            extends: None,
            extends_app_id: None,
            implements: Vec::new(),
            namespace: String::new(),
            package: "pkg".to_string(),
            methods: vec![],
            fields: vec![],
            controls: vec![],
            enum_values: vec![],
            keys: vec![],
            properties: vec![],
            permissions: vec![],
            variables: vec![],
            data_item_tables: vec![],
            external_types: Vec::new(),
        };
        assert!(entry.extends.is_none());
        assert!(entry.methods.is_empty());
        assert!(entry.fields.is_empty());
        assert!(entry.controls.is_empty());
        assert!(entry.enum_values.is_empty());
    }

    #[test]
    fn test_method_symbol_display() {
        let method = MethodSymbol {
            name: "DoSomething".to_string(),
            parameters: vec![
                ParameterSymbol {
                    name: "Input".to_string(),
                    type_name: "Text".to_string(),
                    is_var: false,
                },
                ParameterSymbol {
                    name: "Output".to_string(),
                    type_name: "Integer".to_string(),
                    is_var: true,
                },
            ],
            return_type: Some("Boolean".to_string()),
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        };
        assert_eq!(
            format!("{}", method),
            "DoSomething(Input: Text; var Output: Integer): Boolean"
        );
    }

    #[test]
    fn test_method_symbol_display_no_return() {
        let method = MethodSymbol {
            name: "NoReturn".to_string(),
            parameters: vec![],
            return_type: None,
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        };
        assert_eq!(format!("{}", method), "NoReturn()");
    }

    #[test]
    fn test_parameter_symbol_display() {
        let param = ParameterSymbol {
            name: "X".to_string(),
            type_name: "Decimal".to_string(),
            is_var: false,
        };
        assert_eq!(format!("{}", param), "X: Decimal");

        let var_param = ParameterSymbol {
            name: "Y".to_string(),
            type_name: "Record".to_string(),
            is_var: true,
        };
        assert_eq!(format!("{}", var_param), "var Y: Record");
    }

    #[test]
    fn test_all_extension_kinds_roundtrip() {
        let ext_pairs = [
            (ObjectKind::Table, ObjectKind::TableExtension),
            (ObjectKind::Page, ObjectKind::PageExtension),
            (ObjectKind::Report, ObjectKind::ReportExtension),
            (ObjectKind::Enum, ObjectKind::EnumExtension),
            (
                ObjectKind::PermissionSet,
                ObjectKind::PermissionSetExtension,
            ),
        ];
        for (base, ext) in &ext_pairs {
            assert_eq!(base.extension_kind(), Some(*ext));
            assert_eq!(ext.base_kind(), Some(*base));
            assert!(!base.is_extension());
            assert!(ext.is_extension());
        }
    }

    #[test]
    fn test_kinds_without_extensions() {
        // Profile moved out of this list when ProfileExtension was added
        // when the ProfileExtension object type was added. PageCustomization is
        // NOT here: object_types.json lists it under page's `extensions`, so it
        // is a page extension (see pagecustomization_is_a_page_extension).
        let no_ext = [
            ObjectKind::Codeunit,
            ObjectKind::XmlPort,
            ObjectKind::Query,
            ObjectKind::Interface,
            ObjectKind::ControlAddIn,
            ObjectKind::Entitlement,
            ObjectKind::DotNet,
        ];
        for kind in &no_ext {
            assert!(
                kind.extension_kind().is_none(),
                "{} should have no extension kind",
                kind
            );
            assert!(!kind.is_extension());
        }
    }

    #[test]
    fn pagecustomization_is_a_page_extension() {
        // page.extensions in object_types.json includes pagecustomization.
        assert_eq!(
            ObjectKind::PageCustomization.base_kind(),
            Some(ObjectKind::Page)
        );
        assert!(ObjectKind::PageCustomization.is_extension());
        assert!(ObjectKind::PageCustomization.extension_kind().is_none());
    }

    #[test]
    fn numeric_id_requirement_matches_al_object_headers() {
        let numbered = [
            ObjectKind::Table,
            ObjectKind::TableExtension,
            ObjectKind::Page,
            ObjectKind::PageExtension,
            ObjectKind::Codeunit,
            ObjectKind::Report,
            ObjectKind::ReportExtension,
            ObjectKind::XmlPort,
            ObjectKind::Query,
            ObjectKind::Enum,
            ObjectKind::EnumExtension,
            ObjectKind::PermissionSet,
            ObjectKind::PermissionSetExtension,
        ];
        let named = [
            ObjectKind::Interface,
            ObjectKind::Profile,
            ObjectKind::PageCustomization,
            ObjectKind::ControlAddIn,
            ObjectKind::Entitlement,
            ObjectKind::ProfileExtension,
            ObjectKind::DotNet,
        ];

        assert!(numbered.into_iter().all(ObjectKind::requires_numeric_id));
        assert!(named.into_iter().all(|kind| !kind.requires_numeric_id()));
    }

    #[test]
    fn declaration_id_normalization_is_explicit_and_lossless() {
        assert_eq!(
            ObjectKind::Codeunit.normalize_declaration_id(Some(50100)),
            Ok(50100)
        );
        assert!(matches!(
            ObjectKind::Codeunit.normalize_declaration_id(None),
            Err(DeclarationIdError::Missing { .. })
        ));
        assert!(matches!(
            ObjectKind::Codeunit.normalize_declaration_id(Some(i64::from(i32::MAX) + 1)),
            Err(DeclarationIdError::OutOfRange { .. })
        ));
        assert_eq!(ObjectKind::Interface.normalize_declaration_id(None), Ok(0));
        assert!(matches!(
            ObjectKind::Interface.normalize_declaration_id(Some(50100)),
            Err(DeclarationIdError::Unexpected { .. })
        ));
    }

    #[test]
    fn test_nested_namespaces_deserialization() {
        let json = r#"{
            "Namespaces": [
                {
                    "Name": "Contoso",
                    "Tables": [
                        { "Id": 1, "Name": "NestedTable" }
                    ],
                    "Namespaces": [
                        {
                            "Name": "Sales",
                            "Codeunits": [
                                { "Id": 2, "Name": "DeeplyNested" }
                            ]
                        }
                    ]
                }
            ]
        }"#;
        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("Nested");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.name == "NestedTable"
            && e.kind == ObjectKind::Table
            && e.namespace == "Contoso"));
        assert!(entries.iter().any(|e| e.name == "DeeplyNested"
            && e.kind == ObjectKind::Codeunit
            && e.namespace == "Contoso.Sales"));
    }

    /// `ProfileExtensions` was missing a struct field, so profile extensions
    /// read from `SymbolReference.json` (a real Base Application package is
    /// short one object versus its declared count for exactly this reason)
    /// disappeared during flattening.
    #[test]
    fn test_profile_extensions_are_read_from_symbol_reference_json() {
        let json = r#"{
            "ProfileExtensions": [
                { "Id": 50100, "Name": "MyProfileExt", "TargetObject": "Business Manager" }
            ]
        }"#;
        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("Pkg");
        assert_eq!(entries.len(), 1);
        assert!(entries
            .iter()
            .any(|e| e.kind == ObjectKind::ProfileExtension
                && e.id == 50100
                && e.name == "MyProfileExt"));
    }

    /// Same-named Option fields on different objects stay SEPARATE synthetic
    /// pseudo-enums (they are distinct Option types, and the symbols corpus
    /// contract requires every object's member set to remain visible under
    /// the shared name), and a real enum in *any* namespace must suppress the
    /// same-named synthetics.
    #[test]
    fn synthetic_option_enums_stay_per_object_and_defer_to_real_enums_package_wide() {
        let json = r#"{
            "Tables": [
                { "Id": 1, "Name": "Sales Order", "Fields": [
                    { "Id": 1, "Name": "Status",
                      "TypeDefinition": { "Name": "Option", "OptionMembers": ["Open", "Released"] } },
                    { "Id": 2, "Name": "Priority",
                      "TypeDefinition": { "Name": "Option", "OptionMembers": ["Low", "High"] } }
                ] },
                { "Id": 2, "Name": "Purchase Order", "Fields": [
                    { "Id": 1, "Name": "Status",
                      "TypeDefinition": { "Name": "Option", "OptionMembers": ["Open", "Closed"] } }
                ] }
            ],
            "Namespaces": [
                { "Name": "Other",
                  "EnumTypes": [
                    { "Id": 10, "Name": "Priority",
                      "Values": [ { "Ordinal": 0, "Name": "RealLow" } ] }
                  ] }
            ]
        }"#;
        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("Pkg");

        // A field's members also have to survive on its own declaration.
        // A synthetic name alone cannot distinguish these two Status fields.
        let status_types: Vec<_> = entries
            .iter()
            .flat_map(|e| &e.fields)
            .filter(|field| field.name == "Status")
            .map(|field| field.type_name.as_str())
            .collect();
        assert_eq!(
            status_types,
            [r#"Option "Open","Released""#, r#"Option "Open","Closed""#]
        );
        let status: Vec<_> = entries
            .iter()
            .filter(|e| e.synthetic && e.name == "Status")
            .collect();
        assert_eq!(
            status.len(),
            2,
            "each object's same-named Option field keeps its own synthetic entry"
        );
        // Entries come out in sorted (kind, object, field) order: "Purchase
        // Order" precedes "Sales Order". Each keeps its own positional members.
        let member_sets: Vec<Vec<&str>> = status
            .iter()
            .map(|e| e.enum_values.iter().map(|v| v.name.as_str()).collect())
            .collect();
        assert_eq!(
            member_sets,
            vec![vec!["Open", "Closed"], vec!["Open", "Released"]],
            "every object's member set must remain visible under the shared name"
        );

        assert!(
            !entries.iter().any(|e| e.synthetic && e.name == "Priority"),
            "a real enum in another namespace must suppress the synthetic duplicate"
        );
        assert!(entries
            .iter()
            .any(|e| !e.synthetic && e.kind == ObjectKind::Enum && e.name == "Priority"));
    }

    #[test]
    fn test_deserialize_string_or_int_kind() {
        // Control kind as integer (newer BC versions)
        let json = r#"{ "Name": "ContentArea", "Kind": 0, "Controls": [] }"#;
        let control: ControlJson = serde_json::from_str(json).unwrap();
        assert_eq!(control.kind, "0");

        // Control kind as string (older BC versions)
        let json2 = r#"{ "Name": "ContentArea", "Kind": "Area", "Controls": [] }"#;
        let control2: ControlJson = serde_json::from_str(json2).unwrap();
        assert_eq!(control2.kind, "Area");
    }

    #[test]
    fn test_symbol_entry_serialization_roundtrip() {
        let entry = SymbolEntry {
            synthetic: false,
            kind: ObjectKind::Enum,
            id: 50100,
            name: "MyEnum".to_string(),
            extends: None,
            extends_app_id: None,
            implements: Vec::new(),
            namespace: String::new(),
            package: "test".to_string(),
            methods: vec![],
            fields: vec![],
            controls: vec![],
            enum_values: vec![
                EnumValueSymbol {
                    is_obsolete: false,
                    ordinal: 0,
                    name: "None".to_string(),
                },
                EnumValueSymbol {
                    is_obsolete: false,
                    ordinal: 1,
                    name: "Active".to_string(),
                },
            ],
            keys: vec![],
            properties: vec![],
            permissions: vec![],
            variables: vec![],
            data_item_tables: vec![],
            external_types: Vec::new(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let deserialized: SymbolEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.kind, ObjectKind::Enum);
        assert_eq!(deserialized.name, "MyEnum");
        assert_eq!(deserialized.enum_values.len(), 2);
    }

    /// Base Application 26 moved manufacturing fields into table extensions
    /// in the same app. Its packages name the target in `TargetObject`
    /// (`Target` on report extensions), prefixed with the app id when the
    /// target is in another app; reading only `ExtendsObjectName` left all
    /// 80 table and 41 enum extensions detached from their base object.
    #[test]
    fn package_extensions_attach_through_target_object() {
        let json = r##"{
            "TableExtensions": [
                { "Id": 99000750, "Name": "Mfg. Item", "TargetObject": "Item" }
            ],
            "EnumExtensionTypes": [
                { "Id": 2611, "Name": "Feature To Update - BaseApp",
                  "TargetObject": "#63ca2fa44f034f2ba480172fef340d3f#Feature To Update" }
            ],
            "ReportExtensions": [
                { "Id": 929, "Name": "Asm. Get Demand To Reserve", "Target": "Get Demand To Reserve" }
            ]
        }"##;

        let sr: SymbolReferenceJson = serde_json::from_str(json).unwrap();
        let entries = sr.into_entries("Base Application");
        let extends = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .and_then(|entry| entry.extends.clone())
        };

        assert_eq!(extends("Mfg. Item").as_deref(), Some("Item"));
        assert_eq!(
            extends("Feature To Update - BaseApp").as_deref(),
            Some("Feature To Update")
        );
        let target_app = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .and_then(|entry| entry.extends_app_id.clone())
        };
        assert_eq!(
            target_app("Feature To Update - BaseApp").as_deref(),
            Some("63ca2fa44f034f2ba480172fef340d3f")
        );
        assert_eq!(target_app("Mfg. Item"), None);
        assert_eq!(
            extends("Asm. Get Demand To Reserve").as_deref(),
            Some("Get Demand To Reserve")
        );
    }

    #[test]
    fn package_dependency_matching_uses_guid_and_minimum_version() {
        let package = SymbolPackage {
            internals_visible_to: Vec::new(),
            app_id: "ABC-123".into(),
            name: "Library".into(),
            publisher: "Contoso".into(),
            version: "27.4.10.0".into(),
            objects: vec![],
            object_count: 0,
        };
        let mut dependency = al_types::AppDependency {
            id: "abc-123".into(),
            name: "Renamed Library".into(),
            publisher: "Different Display Publisher".into(),
            version: "27.3.999.0".into(),
        };
        assert!(package.satisfies_dependency(&dependency));

        dependency.version = "28.0.0.0".into();
        assert!(!package.satisfies_dependency(&dependency));
        dependency.version = "27.0.0.0".into();
        dependency.id = "different-id".into();
        assert!(!package.satisfies_dependency(&dependency));
    }

    #[test]
    fn version_comparison_pads_components_and_handles_non_numeric_values() {
        assert!(version_at_least("27.3", "27.3.0.0"));
        assert!(!version_at_least("26.9.999.0", "27.0.0.0"));
        assert!(version_at_least("preview", "PREVIEW"));
        assert!(!version_at_least("preview", "27.0.0.0"));
    }
}
