//! Visibility of dependency symbols at the call site. Built-in methods
//! have their own target flag. A package describes scope with properties
//! on objects and fields, and attributes on methods.

use al_symbols::{
    ComposedObject, FieldSymbol, MethodSymbol, PropertyValue, SymbolEntry, SymbolIndex,
};
use al_types::app_json::{ModuleIdentity, Target};
use al_workspace::Workspace;
use std::sync::Arc;
use url::Url;

#[derive(Clone)]
pub(crate) struct PackageAccess<'a> {
    symbols: &'a SymbolIndex,
    target: Target,
    pub(super) in_extension: bool,
    caller: Option<Arc<ModuleIdentity>>,
}

impl<'a> PackageAccess<'a> {
    pub(crate) fn at(workspace: &'a Workspace, uri: Option<&Url>) -> Self {
        let (target, caller) = uri
            .and_then(|uri| uri.to_file_path().ok())
            .map(|path| workspace.file_index.package_context_for(&path))
            .unwrap_or_default();
        Self {
            symbols: &workspace.symbols,
            target,
            caller,
            in_extension: false,
        }
    }

    fn friend(&self, owner: &SymbolEntry) -> bool {
        self.caller
            .as_ref()
            .is_some_and(|caller| self.symbols.internals_visible_to(owner, caller))
    }

    pub(crate) fn object(&self, entry: &SymbolEntry) -> bool {
        self.properties(&entry.properties, || self.friend(entry))
    }

    fn properties(&self, properties: &[PropertyValue], internal: impl Fn() -> bool) -> bool {
        properties.iter().all(|property| {
            let value = property.value.as_str();
            if property.name.eq_ignore_ascii_case("Access") {
                if value.eq_ignore_ascii_case("Internal") {
                    return internal();
                }
                if value.eq_ignore_ascii_case("Protected") {
                    return self.in_extension;
                }
                return !value.eq_ignore_ascii_case("Local");
            }
            !property.is_unavailable()
                && (self.target == Target::OnPrem
                    || !property.name.eq_ignore_ascii_case("Scope")
                    || !value.eq_ignore_ascii_case("OnPrem"))
        })
    }

    pub(super) fn field(&self, view: &ComposedObject, field: &FieldSymbol) -> bool {
        self.properties(&field.properties, || {
            // Field IDs are unique after composition. Only an internal
            // field needs to look up the extension which supplied it.
            std::iter::once(&view.base)
                .chain(&view.extensions)
                .find(|entry| {
                    entry.fields.iter().any(|candidate| {
                        candidate.id == field.id
                            && candidate.name == field.name
                            && !candidate
                                .properties
                                .iter()
                                .any(PropertyValue::is_unavailable)
                    })
                })
                .is_some_and(|owner| self.friend(owner))
        })
    }

    pub(super) fn method(
        &self,
        view: &ComposedObject,
        mut index: usize,
        method: &MethodSymbol,
    ) -> bool {
        if method.is_local || (method.is_protected && !self.in_extension) {
            return false;
        }
        if method.is_internal {
            // Composition appends each owner's methods in declaration
            // order, including overloads with the same name.
            let owner = std::iter::once(&view.base)
                .chain(&view.extensions)
                .find(|entry| {
                    if index < entry.methods.len() {
                        true
                    } else {
                        index -= entry.methods.len();
                        false
                    }
                });
            if !owner.is_some_and(|entry| self.friend(entry)) {
                return false;
            }
        }
        self.target == Target::OnPrem
            || !method.attributes.iter().any(|attribute| {
                attribute.name.eq_ignore_ascii_case("Scope")
                    && attribute
                        .arguments
                        .first()
                        .is_some_and(|scope| scope.eq_ignore_ascii_case("OnPrem"))
            })
    }
}
