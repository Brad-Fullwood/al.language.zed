//! The property catalog generated from Microsoft's compiler.
//!
//! `data/property_catalog.json` is written by `make property-catalog` from the
//! property tables in `ObjectParser` of Microsoft.Dynamics.Nav.CodeAnalysis.
//! Each table lists the properties one kind of declaration accepts (`Table`,
//! `Field`, `PageAction`, ...) with the value parser and, for an enum value,
//! its options. `make check-property-catalog` fails when the file differs
//! from the toolchain.

use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertyCatalog {
    pub source: String,
    pub toolchain_version: String,
    pub contexts: BTreeMap<String, Vec<PropertyInfo>>,
    pub images: ImageNames,
    /// Trigger names by the compiler's enclosing syntax kind.
    pub triggers: BTreeMap<String, Vec<String>>,
    pub attributes: Vec<AttributeInfo>,
    pub field_types: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AttributeInfo {
    pub name: String,
    pub target: String,
    pub owner: Option<String>,
    pub subtype: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertyInfo {
    pub name: String,
    /// The metadata type: `Boolean`, `Enum`, `Int32` or `String`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The compiler's value parser, for example `EnumLiteral`, `Boolean`,
    /// `ObjectReference` or `ClientSideBooleanExpression`.
    pub parser: String,
    /// What a comma separated list holds: `Field`, `Control`, `Identifier`,
    /// `PermissionSet` and others.
    #[serde(default)]
    pub value_kind: Option<String>,
    /// Where an extension or a customization may set the property:
    /// `None`, `Extensions`, `Customizations` or both.
    pub modification: String,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub deprecated: Option<String>,
    /// The object kind an object reference names, for example `Page`.
    #[serde(default)]
    pub object_kind: Option<String>,
    #[serde(default)]
    pub options: Vec<PropertyOption>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertyOption {
    pub name: String,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub deprecated: Option<String>,
}

/// Image names the compiler accepts for the `Image` property.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageNames {
    pub action: Vec<String>,
    pub action_cue_group: Vec<String>,
    pub field_cue_group: Vec<String>,
    pub role_center_action_group: Vec<String>,
}

/// Where a declaration sits, which decides the properties it may set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modification {
    /// A declaration in the object that owns it: every property applies.
    Owner,
    /// A declaration in an extension object, or `modify(...)` in one.
    Extension,
    /// A declaration in a page customization or a profile.
    Customization,
}

impl PropertyInfo {
    /// Whether a declaration of the given kind may set this property.
    pub fn allowed_in(&self, modification: Modification) -> bool {
        match modification {
            Modification::Owner => true,
            Modification::Extension => self.modification.contains("Extensions"),
            Modification::Customization => self.modification.contains("Customizations"),
        }
    }
}

impl PropertyCatalog {
    /// The properties of one context, for example `Field`.
    pub fn context(&self, name: &str) -> &[PropertyInfo] {
        self.contexts
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// A property of `context` by name, without regard to case.
    pub fn find(&self, context: &str, name: &str) -> Option<&PropertyInfo> {
        self.context(context)
            .iter()
            .find(|property| property.name.eq_ignore_ascii_case(name))
    }

    /// The first property of that name in any context, for a position whose
    /// context is not known.
    pub fn find_anywhere(&self, name: &str) -> Option<&PropertyInfo> {
        self.contexts
            .values()
            .flatten()
            .find(|property| property.name.eq_ignore_ascii_case(name))
    }
}

static PROPERTY_CATALOG: LazyLock<PropertyCatalog> = LazyLock::new(|| {
    let catalog: PropertyCatalog =
        serde_json::from_str(include_str!("../data/property_catalog.json"))
            .expect("property_catalog.json must be valid");
    assert_eq!(
        catalog.source, "ObjectParser",
        "property_catalog.json must come from Microsoft ObjectParser metadata"
    );
    assert!(
        !catalog.toolchain_version.is_empty(),
        "property_catalog.json must identify its source toolchain"
    );
    catalog
});

pub fn property_catalog() -> &'static PropertyCatalog {
    &PROPERTY_CATALOG
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_holds_the_compiler_property_tables() {
        let catalog = property_catalog();
        assert!(catalog.contexts.len() >= 50, "{}", catalog.contexts.len());
        let classification = catalog.find("Field", "dataclassification").unwrap();
        assert_eq!(classification.parser, "EnumLiteral");
        assert!(classification
            .options
            .iter()
            .any(|option| option.name == "CustomerContent"));
        assert_eq!(
            catalog
                .find("Table", "DrillDownPageId")
                .and_then(|p| p.object_kind.as_deref()),
            Some("Page")
        );
        assert!(catalog.images.action.iter().any(|image| image == "Post"));
        assert!(catalog.triggers["Field"]
            .iter()
            .any(|name| name == "OnValidate"));
        assert!(catalog
            .attributes
            .iter()
            .any(|attr| attr.name == "IntegrationEvent"));
        assert!(catalog.field_types.iter().any(|name| name == "Enum"));
    }

    #[test]
    fn modification_limits_extension_properties() {
        let catalog = property_catalog();
        let caption = catalog.find("Field", "Caption").unwrap();
        let classification = catalog.find("Field", "DataClassification").unwrap();
        assert!(caption.allowed_in(Modification::Extension));
        assert!(!classification.allowed_in(Modification::Extension));
        assert!(classification.allowed_in(Modification::Owner));
    }
}
