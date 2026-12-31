//! Cross-extension breaking change analysis.
//!
//! Compare two symbol sets (baseline vs current) to identify breaking changes.
//! Breaking changes are API surface removals or signature changes.

use al_syntax::IdentifierText;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use al_symbols::{MethodSymbol, ObjectKind, SymbolEntry};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BreakingChangeKind {
    ObjectRemoved,
    ObjectIdChanged,
    NamespaceChanged,
    BaseObjectChanged,
    InterfaceRemoved,
    AccessReduced,
    ProcedureRemoved,
    /// Procedure signature changed (parameter added/removed/reordered).
    SignatureChanged,
    /// A parameter was renamed but the signature is unchanged. AL calls are
    /// positional, so no caller has to change.
    ParameterRenamed,
    ReturnTypeChanged,
    /// Field was removed from a table/page.
    FieldRemoved,
    FieldRenamed,
    FieldIdChanged,
    FieldTypeChanged,
    EnumValueRemoved,
    EnumValueOrdinalChanged,
    PermissionReduced,
    /// A table key was removed.
    KeyRemoved,
    /// A table key's field list changed. On the primary key this changes every
    /// stored record's identity and breaks every `Get()` in a dependent app.
    KeyFieldsChanged,
    /// A named page control was removed, which breaks any pageextension that
    /// does `addafter(Name)` or `modify(Name)`.
    ControlRemoved,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakingChange {
    pub kind: BreakingChangeKind,
    pub object: String,
    /// The changed object's kind: a page and a table can share a name.
    pub object_kind: ObjectKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    pub description: String,
    /// Whether a dependent extension has to change to keep compiling.
    ///
    /// False for a change that alters the published surface without breaking a
    /// caller, which `upgrade_report` reports as a warning rather than an
    /// error. Renaming a parameter is the case that matters in practice: AL
    /// calls are positional, so the name is not part of the call contract.
    pub is_breaking: bool,
}

pub fn analyze_breaking_changes(
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
) -> Vec<BreakingChange> {
    let mut changes = Vec::new();

    let baseline_map = build_map(baseline);
    let current_map = build_map(current);

    for (key, old_entry) in &baseline_map {
        let Some(new_entry) = current_map.get(key) else {
            let same_name: Vec<_> = current
                .iter()
                .filter(|candidate| {
                    !candidate.synthetic
                        && candidate.kind == old_entry.kind
                        && candidate.name.is_identifier(&old_entry.name)
                })
                .collect();
            if same_name.len() == 1 && !same_name[0].namespace.is_identifier(&old_entry.namespace) {
                changes.push(BreakingChange {
                    kind: BreakingChangeKind::NamespaceChanged,
                    object: old_entry.name.clone(),
                    object_kind: old_entry.kind,
                    member: None,
                    description: format!(
                        "Object '{}' moved from namespace '{}' to '{}'",
                        old_entry.name,
                        namespace_label(&old_entry.namespace),
                        namespace_label(&same_name[0].namespace)
                    ),
                    is_breaking: true,
                });
                continue;
            }
            changes.push(BreakingChange {
                kind: BreakingChangeKind::ObjectRemoved,
                object: old_entry.name.clone(),
                object_kind: old_entry.kind,
                member: None,
                description: format!(
                    "Object '{}' ({}) was removed",
                    old_entry.name, old_entry.kind
                ),
                is_breaking: true,
            });
            continue;
        };
        diff_object(old_entry, new_entry, &mut changes);
    }

    changes.sort_by(|left, right| {
        left.object
            .identifier_key()
            .cmp(&right.object.identifier_key())
            .then_with(|| left.member.cmp(&right.member))
            .then_with(|| left.description.cmp(&right.description))
    });
    changes
}

/// Checked entry point for user-provided/package-derived surfaces. Duplicate
/// public identities would otherwise be overwritten by a map and could hide a
/// removal, so callers at trust boundaries use this variant.
pub fn analyze_breaking_changes_checked(
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
) -> Result<Vec<BreakingChange>, String> {
    validate_unique_surface("baseline", baseline)?;
    validate_unique_surface("current", current)?;
    Ok(analyze_breaking_changes(baseline, current))
}

fn validate_unique_surface(label: &str, entries: &[SymbolEntry]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for entry in entries.iter().filter(|entry| !entry.synthetic) {
        let key = (
            entry.kind.to_string().to_ascii_lowercase(),
            entry.namespace.identifier_key(),
            entry.name.identifier_key(),
        );
        if !seen.insert(key) {
            return Err(format!(
                "{label} contains duplicate public identity {} {}.{}",
                entry.kind,
                namespace_label(&entry.namespace),
                entry.name
            ));
        }
        validate_entry_surface(label, entry)?;
    }
    Ok(())
}

fn validate_entry_surface(label: &str, entry: &SymbolEntry) -> Result<(), String> {
    let object = format!(
        "{} {}.{}",
        entry.kind,
        namespace_label(&entry.namespace),
        entry.name
    );

    let mut field_names = BTreeSet::new();
    let mut field_ids = BTreeSet::new();
    for field in &entry.fields {
        if !field_names.insert(field.name.identifier_key()) {
            return Err(format!(
                "{label} {object} contains duplicate field name '{}'",
                field.name
            ));
        }
        if !field_ids.insert(field.id) {
            return Err(format!(
                "{label} {object} contains duplicate field ID {}",
                field.id
            ));
        }
    }

    let mut methods = BTreeSet::new();
    for method in public_methods(entry) {
        let signature = (
            method.name.identifier_key(),
            method
                .parameters
                .iter()
                .map(|parameter| (normalize_name(&parameter.type_name), parameter.is_var))
                .collect::<Vec<_>>(),
        );
        if !methods.insert(signature) {
            return Err(format!(
                "{label} {object} contains duplicate public procedure contract '{}'",
                method_label(method)
            ));
        }
    }

    let mut enum_names = BTreeSet::new();
    let mut enum_ordinals = BTreeSet::new();
    for value in &entry.enum_values {
        if !enum_names.insert(value.name.identifier_key()) {
            return Err(format!(
                "{label} {object} contains duplicate enum value name '{}'",
                value.name
            ));
        }
        if !enum_ordinals.insert(value.ordinal) {
            return Err(format!(
                "{label} {object} contains duplicate enum ordinal {}",
                value.ordinal
            ));
        }
    }

    let mut permissions = BTreeSet::new();
    for permission in &entry.permissions {
        if !matches!(permission.permission_object, 0 | 1 | 3 | 5 | 6 | 8 | 9 | 10) {
            return Err(format!(
                "{label} {object} contains unknown permission object code {}",
                permission.permission_object
            ));
        }
        // Five direct R/I/M/D/X bits and, above them, the same five for
        // indirect permissions: Base Application 25 carries masks such as 32,
        // 129 and 257, and allowing only 0..=31 refused every real package.
        if !(0..=1023).contains(&permission.value) {
            return Err(format!(
                "{label} {object} contains invalid permission mask {}",
                permission.value
            ));
        }
        if !permissions.insert((permission.permission_object, permission.object_id)) {
            return Err(format!(
                "{label} {object} contains duplicate permission target {}:{}",
                permission.permission_object, permission.object_id
            ));
        }
    }

    Ok(())
}

fn build_map(entries: &[SymbolEntry]) -> BTreeMap<(String, String, String), &SymbolEntry> {
    entries
        .iter()
        .filter(|entry| !entry.synthetic)
        .map(|entry| {
            (
                (
                    entry.kind.to_string().to_ascii_lowercase(),
                    entry.namespace.identifier_key(),
                    entry.name.identifier_key(),
                ),
                entry,
            )
        })
        .collect()
}

fn namespace_label(namespace: &str) -> &str {
    if namespace.is_empty() {
        "(global)"
    } else {
        namespace
    }
}

fn diff_object(old: &SymbolEntry, new: &SymbolEntry, changes: &mut Vec<BreakingChange>) {
    if old.id != new.id {
        changes.push(BreakingChange {
            kind: BreakingChangeKind::ObjectIdChanged,
            object: old.name.clone(),
            object_kind: old.kind,
            member: None,
            description: format!(
                "Object '{}' ID changed from {} to {}",
                old.name, old.id, new.id
            ),
            is_breaking: true,
        });
    }
    if normalize_optional_name(old.extends.as_deref())
        != normalize_optional_name(new.extends.as_deref())
    {
        changes.push(BreakingChange {
            kind: BreakingChangeKind::BaseObjectChanged,
            object: old.name.clone(),
            object_kind: old.kind,
            member: None,
            description: format!(
                "Base object of '{}' changed from '{}' to '{}'",
                old.name,
                old.extends.as_deref().unwrap_or("(none)"),
                new.extends.as_deref().unwrap_or("(none)")
            ),
            is_breaking: true,
        });
    }
    let new_interfaces: BTreeSet<String> = new
        .implements
        .iter()
        .map(|name| normalize_name(name))
        .collect();
    for interface in &old.implements {
        if !new_interfaces.contains(&normalize_name(interface)) {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::InterfaceRemoved,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(interface.clone()),
                description: format!(
                    "Object '{}' no longer implements interface '{}'",
                    old.name, interface
                ),
                is_breaking: true,
            });
        }
    }
    let was_public = access_level(&old.properties) != "internal";
    let is_public = access_level(&new.properties) != "internal";
    if was_public && !is_public {
        changes.push(BreakingChange {
            kind: BreakingChangeKind::AccessReduced,
            object: old.name.clone(),
            object_kind: old.kind,
            member: None,
            description: format!("Object '{}' access changed to Internal", old.name),
            is_breaking: true,
        });
    }

    if was_public && is_public {
        diff_public_methods(old, new, changes);
    }

    let old_fields: BTreeMap<String, _> = old
        .fields
        .iter()
        .map(|f| (f.name.identifier_key(), f))
        .collect();
    let new_fields: BTreeMap<String, _> = new
        .fields
        .iter()
        .map(|f| (f.name.identifier_key(), f))
        .collect();

    for (name_lower, old_field) in &old_fields {
        let Some(new_field) = new_fields.get(name_lower) else {
            if let Some(renamed) = new.fields.iter().find(|field| field.id == old_field.id) {
                changes.push(BreakingChange {
                    kind: BreakingChangeKind::FieldRenamed,
                    object: old.name.clone(),
                    object_kind: old.kind,
                    member: Some(old_field.name.clone()),
                    description: format!(
                        "Field '{}' (ID {}) in '{}' was renamed to '{}'",
                        old_field.name, old_field.id, old.name, renamed.name
                    ),
                    is_breaking: true,
                });
                continue;
            }
            changes.push(BreakingChange {
                kind: BreakingChangeKind::FieldRemoved,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_field.name.clone()),
                description: format!("Field '{}' was removed from '{}'", old_field.name, old.name),
                is_breaking: true,
            });
            continue;
        };
        if old_field.id != new_field.id {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::FieldIdChanged,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_field.name.clone()),
                description: format!(
                    "Field '{}' in '{}' changed ID from {} to {}",
                    old_field.name, old.name, old_field.id, new_field.id
                ),
                is_breaking: true,
            });
        }
        if normalize_name(&old_field.type_name) != normalize_name(&new_field.type_name) {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::FieldTypeChanged,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_field.name.clone()),
                description: format!(
                    "Field '{}' in '{}' changed type from '{}' to '{}'",
                    old_field.name, old.name, old_field.type_name, new_field.type_name
                ),
                is_breaking: true,
            });
        }
        if access_level(&old_field.properties) != "internal"
            && access_level(&new_field.properties) == "internal"
        {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::AccessReduced,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_field.name.clone()),
                description: format!(
                    "Field '{}' in '{}' access changed to Internal",
                    old_field.name, old.name
                ),
                is_breaking: true,
            });
        }
    }

    for old_val in &old.enum_values {
        let current_value = new
            .enum_values
            .iter()
            .find(|value| value.name.is_identifier(&old_val.name));
        let Some(current_value) = current_value else {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::EnumValueRemoved,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_val.name.clone()),
                description: format!(
                    "Enum value '{}' was removed from '{}'",
                    old_val.name, old.name
                ),
                is_breaking: true,
            });
            continue;
        };
        if old_val.ordinal != current_value.ordinal {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::EnumValueOrdinalChanged,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_val.name.clone()),
                description: format!(
                    "Enum value '{}' in '{}' changed ordinal from {} to {}",
                    old_val.name, old.name, old_val.ordinal, current_value.ordinal
                ),
                is_breaking: true,
            });
        }
    }

    diff_keys(old, new, changes);
    diff_controls(old, new, changes);

    for old_permission in &old.permissions {
        let current = new.permissions.iter().find(|permission| {
            permission.permission_object == old_permission.permission_object
                && permission.object_id == old_permission.object_id
        });
        if current.is_none_or(|permission| {
            permission.value & old_permission.value != old_permission.value
        }) {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::PermissionReduced,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(format!(
                    "{}:{}",
                    old_permission.permission_object, old_permission.object_id
                )),
                description: format!(
                    "Permission grant {}:{} in '{}' was removed or reduced from mask {}",
                    old_permission.permission_object,
                    old_permission.object_id,
                    old.name,
                    old_permission.value
                ),
                is_breaking: true,
            });
        }
    }
}

/// Diff a table's keys by name and field list.
///
/// A key's field list is its identity in SQL: changing the primary key changes
/// every stored record's identity and breaks every `Get()` a dependent app
/// makes against the table.
fn diff_keys(old: &SymbolEntry, new: &SymbolEntry, changes: &mut Vec<BreakingChange>) {
    for old_key in &old.keys {
        let Some(new_key) = new
            .keys
            .iter()
            .find(|key| key.name.is_identifier(&old_key.name))
        else {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::KeyRemoved,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_key.name.clone()),
                description: format!(
                    "Key '{}' ({}) was removed from '{}'",
                    old_key.name,
                    key_fields(old_key),
                    old.name
                ),
                is_breaking: true,
            });
            continue;
        };
        let old_fields: Vec<String> = old_key
            .field_names
            .iter()
            .map(|f| normalize_name(f))
            .collect();
        let new_fields: Vec<String> = new_key
            .field_names
            .iter()
            .map(|f| normalize_name(f))
            .collect();
        if old_fields != new_fields {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::KeyFieldsChanged,
                object: old.name.clone(),
                object_kind: old.kind,
                member: Some(old_key.name.clone()),
                description: format!(
                    "Key '{}' in '{}' changed fields from ({}) to ({})",
                    old_key.name,
                    old.name,
                    key_fields(old_key),
                    key_fields(new_key)
                ),
                is_breaking: true,
            });
        }
    }
}

fn key_fields(key: &al_symbols::KeySymbol) -> String {
    key.field_names.join(", ")
}

/// Diff a page's named controls, including nested ones.
fn diff_controls(old: &SymbolEntry, new: &SymbolEntry, changes: &mut Vec<BreakingChange>) {
    let current = control_names(&new.controls);
    for (normalized, name) in control_names(&old.controls) {
        if current.contains_key(&normalized) {
            continue;
        }
        changes.push(BreakingChange {
            kind: BreakingChangeKind::ControlRemoved,
            object: old.name.clone(),
            object_kind: old.kind,
            member: Some(name.clone()),
            description: format!("Control '{name}' was removed from '{}'", old.name),
            is_breaking: true,
        });
    }
}

/// Every named control in the tree, as `normalized -> name as written`.
fn control_names(controls: &[al_symbols::ControlSymbol]) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let mut stack: Vec<&al_symbols::ControlSymbol> = controls.iter().collect();
    while let Some(control) = stack.pop() {
        if !control.name.trim().is_empty() {
            names.insert(normalize_name(&control.name), control.name.clone());
        }
        stack.extend(control.children.iter());
    }
    names
}

fn public_methods(object: &SymbolEntry) -> impl Iterator<Item = &MethodSymbol> {
    object
        .methods
        .iter()
        .filter(|method| !method.is_local && !method.is_internal)
}

fn public_overloads(object: &SymbolEntry) -> BTreeMap<String, Vec<&MethodSymbol>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for method in public_methods(object) {
        groups
            .entry(method.name.identifier_key())
            .or_default()
            .push(method);
    }
    groups
}

fn diff_public_methods(old: &SymbolEntry, new: &SymbolEntry, changes: &mut Vec<BreakingChange>) {
    let mut current = public_overloads(new);
    for (name, baseline) in public_overloads(old) {
        let mut remaining = current.remove(&name).unwrap_or_default();
        // Reserve every preserved contract before pairing changes. A surviving
        // sibling cannot also be the replacement for a removed overload.
        let mut unmatched = Vec::new();
        for old_method in baseline {
            if let Some(index) = remaining
                .iter()
                .position(|method| parameter_contract_matches(old_method, method))
            {
                check_matching_signature(old, old_method, remaining.swap_remove(index), changes);
            } else {
                unmatched.push(old_method);
            }
        }

        for &old_method in &unmatched {
            if remaining.is_empty() {
                changes.push(BreakingChange {
                    kind: BreakingChangeKind::ProcedureRemoved,
                    object: old.name.clone(),
                    object_kind: old.kind,
                    member: Some(old_method.name.clone()),
                    description: format!(
                        "Public procedure '{}' was removed from '{}'",
                        method_label(old_method),
                        old.name
                    ),
                    is_breaking: true,
                });
            } else if unmatched.len() == 1 && remaining.len() == 1 {
                check_incompatible_signature(old, old_method, remaining[0], changes);
            } else {
                changes.push(BreakingChange {
                    kind: BreakingChangeKind::SignatureChanged,
                    object: old.name.clone(),
                    object_kind: old.kind,
                    member: Some(old_method.name.clone()),
                    description: format!(
                        "No current overload of '{}' preserves baseline signature {}",
                        old_method.name,
                        method_label(old_method)
                    ),
                    is_breaking: true,
                });
            }
        }
    }
}

fn check_incompatible_signature(
    object: &SymbolEntry,
    old: &MethodSymbol,
    new: &MethodSymbol,
    changes: &mut Vec<BreakingChange>,
) {
    if old.parameters.len() != new.parameters.len() {
        changes.push(BreakingChange {
            kind: BreakingChangeKind::SignatureChanged,
            object: object.name.clone(),
            object_kind: object.kind,
            member: Some(old.name.clone()),
            description: format!(
                "Procedure '{}' parameter count changed from {} to {}",
                method_label(old),
                old.parameters.len(),
                new.parameters.len()
            ),
            is_breaking: true,
        });
        return;
    }
    for (index, (old_parameter, new_parameter)) in
        old.parameters.iter().zip(&new.parameters).enumerate()
    {
        if normalize_name(&old_parameter.type_name) != normalize_name(&new_parameter.type_name) {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::SignatureChanged,
                object: object.name.clone(),
                object_kind: object.kind,
                member: Some(old.name.clone()),
                description: format!(
                    "Parameter {} type changed from '{}' to '{}' in '{}'",
                    index + 1,
                    old_parameter.type_name,
                    new_parameter.type_name,
                    method_label(old)
                ),
                is_breaking: true,
            });
        }
        if old_parameter.is_var != new_parameter.is_var {
            changes.push(BreakingChange {
                kind: BreakingChangeKind::SignatureChanged,
                object: object.name.clone(),
                object_kind: object.kind,
                member: Some(old.name.clone()),
                description: format!(
                    "Parameter {} '{}' modifier changed from {} to {} in '{}'",
                    index + 1,
                    old_parameter.name,
                    if old_parameter.is_var {
                        "var"
                    } else {
                        "non-var"
                    },
                    if new_parameter.is_var {
                        "var"
                    } else {
                        "non-var"
                    },
                    method_label(old)
                ),
                is_breaking: true,
            });
        }
    }
}

fn check_matching_signature(
    object: &SymbolEntry,
    old: &MethodSymbol,
    new: &MethodSymbol,
    changes: &mut Vec<BreakingChange>,
) {
    // Return type change. AL type names are case-insensitive, so compare
    // normalized — matching the parameter-type comparison below.
    let old_ret = old.return_type.as_deref();
    let new_ret = new.return_type.as_deref();
    if old_ret.map(IdentifierText::identifier_key) != new_ret.map(IdentifierText::identifier_key) {
        changes.push(BreakingChange {
            kind: BreakingChangeKind::ReturnTypeChanged,
            object: object.name.clone(),
            object_kind: object.kind,
            member: Some(old.name.clone()),
            description: format!(
                "Return type of '{}' changed from '{}' to '{}'",
                method_label(old),
                old_ret.unwrap_or("(none)"),
                new_ret.unwrap_or("(none)")
            ),
            is_breaking: true,
        });
    }

    for (index, (old_parameter, new_parameter)) in
        old.parameters.iter().zip(&new.parameters).enumerate()
    {
        if !old_parameter.name.is_identifier(&new_parameter.name) {
            // Not breaking: AL has no named arguments, so a call site names
            // nothing but the procedure. Reporting this as an error failed the
            // breaking-change gate on any release that tidied up a parameter
            // name.
            changes.push(BreakingChange {
                kind: BreakingChangeKind::ParameterRenamed,
                object: object.name.clone(),
                object_kind: object.kind,
                member: Some(old.name.clone()),
                description: format!(
                    "Parameter {} in '{}' was renamed from '{}' to '{}'",
                    index + 1,
                    method_label(old),
                    old_parameter.name,
                    new_parameter.name
                ),
                is_breaking: false,
            });
        }
    }
}

fn parameter_contract_matches(old: &MethodSymbol, new: &MethodSymbol) -> bool {
    old.parameters.len() == new.parameters.len()
        && old
            .parameters
            .iter()
            .zip(&new.parameters)
            .all(|(old, new)| {
                normalize_name(&old.type_name) == normalize_name(&new.type_name)
                    && old.is_var == new.is_var
            })
}

fn method_label(method: &MethodSymbol) -> String {
    let parameters = method
        .parameters
        .iter()
        .map(|parameter| {
            format!(
                "{}{}",
                if parameter.is_var { "var " } else { "" },
                parameter.type_name
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}({parameters})", method.name)
}

fn normalize_name(value: &str) -> String {
    value.unquote_identifier().identifier_key()
}

fn normalize_optional_name(value: Option<&str>) -> Option<String> {
    value.map(normalize_name)
}

fn access_level(properties: &[al_symbols::PropertyValue]) -> String {
    properties
        .iter()
        .find(|property| property.name.eq_ignore_ascii_case("Access"))
        .map(|property| normalize_name(&property.value))
        .unwrap_or_else(|| "public".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::{
        EnumValueSymbol, FieldSymbol, MethodSymbol, ObjectKind, ParameterSymbol, PermissionSymbol,
        PropertyValue, SymbolEntry,
    };

    fn make_codeunit(name: &str, methods: Vec<MethodSymbol>) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 50100,
            name: name.to_string(),
            package: "Test".to_string(),
            methods,
            ..Default::default()
        }
    }

    fn make_method(name: &str, params: Vec<ParameterSymbol>, ret: Option<String>) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: params,
            return_type: ret,
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    fn make_param(name: &str, ty: &str) -> ParameterSymbol {
        ParameterSymbol {
            name: name.to_string(),
            type_name: ty.to_string(),
            is_var: false,
        }
    }

    fn make_var_param(name: &str, ty: &str, is_var: bool) -> ParameterSymbol {
        ParameterSymbol {
            name: name.to_string(),
            type_name: ty.to_string(),
            is_var,
        }
    }

    fn property(name: &str, value: &str) -> PropertyValue {
        PropertyValue {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    fn has_kind(changes: &[BreakingChange], kind: BreakingChangeKind) -> bool {
        changes.iter().any(|change| change.kind == kind)
    }

    #[test]
    fn detects_removed_object() {
        let baseline = vec![make_codeunit("Sales Post", vec![])];
        let current: Vec<SymbolEntry> = vec![];

        let changes = analyze_breaking_changes(&baseline, &current);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::ObjectRemoved && c.object == "Sales Post"),
            "Should detect removed object: {:?}",
            changes
        );
    }

    #[test]
    fn detects_removed_procedure() {
        let old_cu = make_codeunit("My CU", vec![make_method("PublicProc", vec![], None)]);
        let new_cu = make_codeunit("My CU", vec![]);

        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::ProcedureRemoved
                    && c.member.as_deref() == Some("PublicProc")),
            "Should detect removed procedure: {:?}",
            changes
        );
    }

    #[test]
    fn detects_signature_change() {
        let old_cu = make_codeunit(
            "My CU",
            vec![make_method(
                "Process",
                vec![make_param("Amount", "Decimal")],
                None,
            )],
        );
        let new_cu = make_codeunit(
            "My CU",
            vec![make_method(
                "Process",
                vec![make_param("Amount", "Integer")],
                None,
            )],
        );

        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::SignatureChanged),
            "Should detect parameter type change: {:?}",
            changes
        );
    }

    #[test]
    fn no_changes_for_identical_symbols() {
        let cu = make_codeunit(
            "My CU",
            vec![make_method(
                "Process",
                vec![make_param("Amount", "Decimal")],
                None,
            )],
        );

        let baseline = std::slice::from_ref(&cu);
        let changes = analyze_breaking_changes(baseline, baseline);
        assert!(changes.is_empty(), "No changes for identical symbols");
    }

    #[test]
    fn detects_removed_field() {
        let old_table = SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base".to_string(),
            fields: vec![
                FieldSymbol {
                    id: 1,
                    name: "No.".to_string(),
                    type_name: "Code".to_string(),
                    properties: vec![],
                },
                FieldSymbol {
                    id: 2,
                    name: "Old Field".to_string(),
                    type_name: "Text".to_string(),
                    properties: vec![],
                },
            ],
            ..Default::default()
        };

        let new_table = SymbolEntry {
            fields: vec![FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code".to_string(),
                properties: vec![],
            }],
            ..old_table.clone()
        };

        let changes = analyze_breaking_changes(&[old_table], &[new_table]);

        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::FieldRemoved
                    && c.member.as_deref() == Some("Old Field")),
            "Should detect removed field: {:?}",
            changes
        );
    }

    #[test]
    fn local_procedures_not_breaking() {
        let old_cu = make_codeunit(
            "My CU",
            vec![MethodSymbol {
                name: "LocalHelper".to_string(),
                parameters: vec![],
                return_type: None,
                attributes: vec![],
                is_local: true,
                is_internal: false,
                is_protected: false,
            }],
        );
        let new_cu = make_codeunit("My CU", vec![]);

        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            !changes
                .iter()
                .any(|c| c.member.as_deref() == Some("LocalHelper")),
            "Local procedures should not be flagged as breaking"
        );
    }

    #[test]
    fn detects_return_type_change() {
        let old_cu = make_codeunit(
            "Calc",
            vec![make_method("Total", vec![], Some("Decimal".to_string()))],
        );
        let new_cu = make_codeunit(
            "Calc",
            vec![make_method("Total", vec![], Some("Integer".to_string()))],
        );
        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::ReturnTypeChanged
                    && c.member.as_deref() == Some("Total")),
            "ReturnTypeChanged must be reported: {changes:?}"
        );
    }

    #[test]
    fn detects_enum_value_removed() {
        use al_symbols::EnumValueSymbol;
        let make_enum = |values: Vec<&str>| SymbolEntry {
            kind: ObjectKind::Enum,
            id: 50100,
            name: "Status".to_string(),
            package: "Test".to_string(),
            enum_values: values
                .into_iter()
                .enumerate()
                .map(|(i, n)| EnumValueSymbol {
                    is_obsolete: false,
                    ordinal: i as i32,
                    name: n.to_string(),
                })
                .collect(),
            ..Default::default()
        };
        let baseline = vec![make_enum(vec!["Open", "Pending", "Closed"])];
        let current = vec![make_enum(vec!["Open", "Closed"])];
        let changes = analyze_breaking_changes(&baseline, &current);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::EnumValueRemoved
                    && c.member.as_deref() == Some("Pending")),
            "EnumValueRemoved must be reported when a value disappears: {changes:?}"
        );
    }

    #[test]
    fn detects_signature_change_parameter_count() {
        let old_cu = make_codeunit(
            "API",
            vec![make_method("Send", vec![make_param("Body", "Text")], None)],
        );
        let new_cu = make_codeunit(
            "API",
            vec![make_method(
                "Send",
                vec![make_param("Body", "Text"), make_param("Timeout", "Integer")],
                None,
            )],
        );
        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::SignatureChanged
                    && c.member.as_deref() == Some("Send")),
            "SignatureChanged must be reported on parameter-count delta: {changes:?}"
        );
    }

    #[test]
    fn detects_parameter_var_modifier_change() {
        // A parameter flipping between value and reference passing is breaking.
        let old_cu = make_codeunit(
            "API",
            vec![make_method(
                "Process",
                vec![make_var_param("Rec", "Record Customer", false)],
                None,
            )],
        );
        let new_cu = make_codeunit(
            "API",
            vec![make_method(
                "Process",
                vec![make_var_param("Rec", "Record Customer", true)],
                None,
            )],
        );
        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::SignatureChanged
                    && c.member.as_deref() == Some("Process")
                    && c.description.contains("modifier changed")),
            "var modifier change must be reported as SignatureChanged: {changes:?}"
        );
    }

    #[test]
    fn return_type_change_is_case_insensitive() {
        // AL type names are case-insensitive; a pure case difference in the
        // return type must NOT be reported as a breaking change.
        let old_cu = make_codeunit(
            "Calc",
            vec![make_method("Total", vec![], Some("Decimal".to_string()))],
        );
        let new_cu = make_codeunit(
            "Calc",
            vec![make_method("Total", vec![], Some("decimal".to_string()))],
        );
        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            !changes
                .iter()
                .any(|c| c.kind == BreakingChangeKind::ReturnTypeChanged),
            "case-only return type difference must not be breaking: {changes:?}"
        );
    }

    #[test]
    fn return_type_change_description_is_human_readable() {
        // Description must read 'Decimal'/'(none)', never Debug 'Some(...)'.
        let old_cu = make_codeunit(
            "Calc",
            vec![make_method("Total", vec![], Some("Decimal".to_string()))],
        );
        let new_cu = make_codeunit("Calc", vec![make_method("Total", vec![], None)]);
        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        let change = changes
            .iter()
            .find(|c| c.kind == BreakingChangeKind::ReturnTypeChanged)
            .expect("return type change reported");
        assert!(
            !change.description.contains("Some("),
            "description must not contain Debug formatting: {}",
            change.description
        );
        assert!(
            change.description.contains("'Decimal'") && change.description.contains("'(none)'"),
            "description should use clean values: {}",
            change.description
        );
    }

    #[test]
    fn adding_procedure_is_not_breaking() {
        let old_cu = make_codeunit("My CU", vec![]);
        let new_cu = make_codeunit("My CU", vec![make_method("NewProc", vec![], None)]);

        let changes = analyze_breaking_changes(&[old_cu], &[new_cu]);
        assert!(
            changes.is_empty(),
            "Adding a procedure is not a breaking change"
        );
    }

    #[test]
    fn detects_object_identity_base_interface_and_access_contract_changes() {
        let mut baseline = make_codeunit("Published API", Vec::new());
        baseline.extends = Some("Old Base".to_string());
        baseline.implements = vec!["IKeep".to_string(), "IRemoved".to_string()];
        baseline.properties = vec![property("Access", "Public")];

        let mut current = baseline.clone();
        current.id = 50101;
        current.extends = Some("New Base".to_string());
        current.implements = vec!["IKeep".to_string()];
        current.properties = vec![property("Access", "Internal")];

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        for kind in [
            BreakingChangeKind::ObjectIdChanged,
            BreakingChangeKind::BaseObjectChanged,
            BreakingChangeKind::InterfaceRemoved,
            BreakingChangeKind::AccessReduced,
        ] {
            assert!(
                has_kind(&changes, kind.clone()),
                "missing {kind:?}: {changes:?}"
            );
        }
    }

    #[test]
    fn detects_namespace_move_without_reporting_removal() {
        let mut baseline = make_codeunit("Published API", Vec::new());
        baseline.namespace = "Contoso.Legacy".to_string();
        let mut current = baseline.clone();
        current.namespace = "Contoso.Current".to_string();

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        assert!(has_kind(&changes, BreakingChangeKind::NamespaceChanged));
        assert!(!has_kind(&changes, BreakingChangeKind::ObjectRemoved));
    }

    #[test]
    fn detects_field_rename_id_type_and_access_changes() {
        let baseline = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50100,
            name: "Published Table".to_string(),
            fields: vec![
                FieldSymbol {
                    id: 1,
                    name: "Legacy Name".to_string(),
                    type_name: "Text[100]".to_string(),
                    properties: Vec::new(),
                },
                FieldSymbol {
                    id: 2,
                    name: "Stable Name".to_string(),
                    type_name: "Integer".to_string(),
                    properties: vec![property("Access", "Public")],
                },
            ],
            ..Default::default()
        };
        let current = SymbolEntry {
            fields: vec![
                FieldSymbol {
                    id: 1,
                    name: "Current Name".to_string(),
                    type_name: "Text[100]".to_string(),
                    properties: Vec::new(),
                },
                FieldSymbol {
                    id: 20,
                    name: "Stable Name".to_string(),
                    type_name: "Decimal".to_string(),
                    properties: vec![property("Access", "Internal")],
                },
            ],
            ..baseline.clone()
        };

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        for kind in [
            BreakingChangeKind::FieldRenamed,
            BreakingChangeKind::FieldIdChanged,
            BreakingChangeKind::FieldTypeChanged,
            BreakingChangeKind::AccessReduced,
        ] {
            assert!(
                has_kind(&changes, kind.clone()),
                "missing {kind:?}: {changes:?}"
            );
        }
    }

    #[test]
    fn detects_enum_ordinal_and_permission_reductions() {
        let baseline_enum = SymbolEntry {
            kind: ObjectKind::Enum,
            id: 50100,
            name: "Published Status".to_string(),
            enum_values: vec![EnumValueSymbol {
                is_obsolete: false,
                ordinal: 1,
                name: "Open".to_string(),
            }],
            ..Default::default()
        };
        let current_enum = SymbolEntry {
            enum_values: vec![EnumValueSymbol {
                is_obsolete: false,
                ordinal: 5,
                name: "Open".to_string(),
            }],
            ..baseline_enum.clone()
        };

        let baseline_permissions = SymbolEntry {
            kind: ObjectKind::PermissionSet,
            id: 50101,
            name: "Published Permissions".to_string(),
            permissions: vec![PermissionSymbol {
                permission_object: 5,
                object_id: 80,
                value: 17,
            }],
            ..Default::default()
        };
        let current_permissions = SymbolEntry {
            permissions: vec![PermissionSymbol {
                permission_object: 5,
                object_id: 80,
                value: 1,
            }],
            ..baseline_permissions.clone()
        };

        let changes = analyze_breaking_changes(
            &[baseline_enum, baseline_permissions],
            &[current_enum, current_permissions],
        );
        assert!(has_kind(
            &changes,
            BreakingChangeKind::EnumValueOrdinalChanged
        ));
        assert!(has_kind(&changes, BreakingChangeKind::PermissionReduced));
    }

    #[test]
    fn detects_parameter_rename_in_preserved_overload() {
        let baseline = make_codeunit(
            "Published API",
            vec![make_method(
                "Process",
                vec![make_param("OldName", "Text")],
                None,
            )],
        );
        let current = make_codeunit(
            "Published API",
            vec![make_method(
                "Process",
                vec![make_param("NewName", "Text")],
                None,
            )],
        );

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        let rename = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::ParameterRenamed)
            .unwrap_or_else(|| panic!("no parameter rename reported: {changes:?}"));
        assert!(rename.description.contains("renamed"));
        // AL calls are positional, so no caller has to change.
        assert!(!rename.is_breaking);
    }

    /// Removing a public procedure and changing a signature do break callers,
    /// so both stay breaking while a parameter rename does not.
    #[test]
    fn removal_and_signature_change_stay_breaking() {
        let baseline = make_codeunit(
            "Published API",
            vec![
                make_method("Post", vec![make_param("Header", "Record")], None),
                make_method("Gone", Vec::new(), None),
            ],
        );
        let current = make_codeunit(
            "Published API",
            vec![make_method(
                "Post",
                vec![make_param("Header", "Record"), make_param("Line", "Record")],
                None,
            )],
        );

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        let removed = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::ProcedureRemoved)
            .unwrap_or_else(|| panic!("no removal reported: {changes:?}"));
        assert!(removed.is_breaking);
        let signature = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::SignatureChanged)
            .unwrap_or_else(|| panic!("no signature change reported: {changes:?}"));
        assert!(signature.is_breaking);
    }

    fn make_table(name: &str, keys: Vec<al_symbols::KeySymbol>) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Table,
            id: 50100,
            name: name.to_string(),
            package: "Test".to_string(),
            keys,
            ..SymbolEntry::default()
        }
    }

    fn key(name: &str, fields: &[&str]) -> al_symbols::KeySymbol {
        al_symbols::KeySymbol {
            name: name.to_string(),
            field_names: fields.iter().map(|f| f.to_string()).collect(),
            properties: Vec::new(),
        }
    }

    /// Changing a primary key changes every stored record's identity and
    /// breaks every Get() a dependent app makes.
    #[test]
    fn a_changed_key_field_list_is_breaking() {
        let baseline = make_table("Shipment Log", vec![key("PK", &["Entry No."])]);
        let current = make_table(
            "Shipment Log",
            vec![key("PK", &["Document No.", "Line No."])],
        );

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        let change = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::KeyFieldsChanged)
            .unwrap_or_else(|| panic!("no key change reported: {changes:?}"));
        assert!(change.is_breaking);
        assert!(change.description.contains("Entry No."));
        assert!(change.description.contains("Document No., Line No."));
    }

    #[test]
    fn breaking_change_message_names_old_then_new() {
        let baseline = make_table("Customer", vec![key("PK", &["No."])]);
        let current = make_table("Customer", vec![key("PK", &["No.", "Name"])]);
        let changes = analyze_breaking_changes(&[baseline], &[current]);
        let change = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::KeyFieldsChanged)
            .expect("key change");
        assert_eq!(
            change.description,
            "Key 'PK' in 'Customer' changed fields from (No.) to (No., Name)"
        );
    }

    #[test]
    fn a_removed_key_is_breaking() {
        let baseline = make_table(
            "Shipment Log",
            vec![key("PK", &["Entry No."]), key("ByDate", &["Posting Date"])],
        );
        let current = make_table("Shipment Log", vec![key("PK", &["Entry No."])]);

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        assert!(
            changes
                .iter()
                .any(|change| change.kind == BreakingChangeKind::KeyRemoved
                    && change.member.as_deref() == Some("ByDate")),
            "{changes:?}"
        );
    }

    /// A pageextension targets a control by name with addafter or modify, so
    /// removing one breaks it.
    #[test]
    fn a_removed_page_control_is_breaking() {
        let control =
            |name: &str, children: Vec<al_symbols::ControlSymbol>| al_symbols::ControlSymbol {
                name: name.to_string(),
                kind: "field".to_string(),
                children,
            };
        let page = |controls: Vec<al_symbols::ControlSymbol>| SymbolEntry {
            kind: ObjectKind::Page,
            id: 50100,
            name: "Shipment Card".to_string(),
            package: "Test".to_string(),
            controls,
            ..SymbolEntry::default()
        };
        let baseline = page(vec![control(
            "General",
            vec![
                control("Discount", Vec::new()),
                control("Amount", Vec::new()),
            ],
        )]);
        let current = page(vec![control(
            "General",
            vec![control("Amount", Vec::new())],
        )]);

        let changes = analyze_breaking_changes(&[baseline], &[current]);
        let change = changes
            .iter()
            .find(|change| change.kind == BreakingChangeKind::ControlRemoved)
            .unwrap_or_else(|| panic!("no control removal reported: {changes:?}"));
        assert_eq!(change.member.as_deref(), Some("Discount"));
        assert!(change.is_breaking);
    }

    #[test]
    fn checked_analysis_rejects_ambiguous_or_invalid_surfaces() {
        let duplicate = make_codeunit("Duplicate", Vec::new());
        let error = analyze_breaking_changes_checked(&[duplicate.clone(), duplicate], &[])
            .expect_err("duplicate object identity must fail");
        assert!(error.contains("duplicate public identity"), "{error}");

        let invalid_fields = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50100,
            name: "Invalid Fields".to_string(),
            fields: vec![
                FieldSymbol {
                    id: 1,
                    name: "First".to_string(),
                    type_name: "Text".to_string(),
                    properties: Vec::new(),
                },
                FieldSymbol {
                    id: 1,
                    name: "Second".to_string(),
                    type_name: "Text".to_string(),
                    properties: Vec::new(),
                },
            ],
            ..Default::default()
        };
        let error = analyze_breaking_changes_checked(&[invalid_fields], &[])
            .expect_err("duplicate field IDs must fail");
        assert!(error.contains("duplicate field ID"), "{error}");

        let invalid_permissions = SymbolEntry {
            kind: ObjectKind::PermissionSet,
            id: 50101,
            name: "Invalid Permissions".to_string(),
            permissions: vec![PermissionSymbol {
                permission_object: 5,
                object_id: 80,
                value: 1024,
            }],
            ..Default::default()
        };
        let error = analyze_breaking_changes_checked(&[invalid_permissions], &[])
            .expect_err("unknown permission bits must fail");
        assert!(error.contains("invalid permission mask"), "{error}");

        // Indirect bits sit above the direct ones; Microsoft's own packages
        // use them, so they are a valid surface.
        let indirect = SymbolEntry {
            kind: ObjectKind::PermissionSet,
            id: 50102,
            name: "Indirect Permissions".to_string(),
            permissions: vec![PermissionSymbol {
                permission_object: 0,
                object_id: 18,
                value: 129,
            }],
            ..Default::default()
        };
        analyze_breaking_changes_checked(&[indirect], &[])
            .expect("an indirect permission bit is a valid mask");
    }

    #[test]
    fn internal_method_does_not_duplicate_a_public_contract() {
        let public = make_method("RunBatch", vec![], None);
        let mut internal = public.clone();
        internal.is_internal = true;
        let app = [make_codeunit("Batch", vec![public, internal])];
        assert!(analyze_breaking_changes_checked(&app, &app)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn emitted_internal_overloads_do_not_form_public_contracts() {
        let app = |methods: &str| emitted_symbols(&format!("codeunit 50101 Batch {{ {methods} }}"));
        let integer = "procedure RunBatch(Item: Integer) begin end;";
        let text = "procedure RunBatch(Item: Text) begin end;";
        let mixed = app(&format!("internal {integer} {text}"));
        let public = app(&format!("{text} {integer}"));
        let sibling = app(text);
        assert_eq!(mixed[0].methods.len(), 2);
        assert!(mixed[0].methods.iter().all(|method| !method.is_local));
        assert_eq!(mixed[0].methods.iter().filter(|m| m.is_internal).count(), 1);

        for current in [
            &sibling,
            &public,
            &app(&format!(
                "{text} internal {}",
                integer.replace("Integer", "Date")
            )),
        ] {
            assert!(analyze_breaking_changes_checked(&mixed, current)
                .unwrap()
                .is_empty());
        }
        for (baseline, current, missing) in [
            (&public, &mixed, "Integer"),
            (&mixed, &app(&format!("internal {integer}")), "Text"),
        ] {
            let changes = analyze_breaking_changes_checked(baseline, current).unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].kind, BreakingChangeKind::ProcedureRemoved);
            assert!(changes[0].is_breaking);
            assert!(changes[0].description.contains(missing));
        }
    }

    fn emitted_symbols(text: &str) -> Vec<SymbolEntry> {
        let objects = al_emit::extract_objects(text, "src/Setup.al");
        let meta = al_emit::SymbolRefMeta {
            runtime_version: "14.0".into(),
            app_id: "aaaaaaaa-1111-2222-3333-444444444444".into(),
            name: "App".into(),
            publisher: "P".into(),
            version: "1.0.0.0".into(),
        };
        let document = al_emit::build_symbol_reference(&objects, &meta, &Default::default());
        al_symbols::read_symbol_reference_bytes(&serde_json::to_vec(&document).unwrap(), "App")
            .unwrap()
    }

    #[test]
    fn emitted_overloads_reserve_the_unchanged_sibling_before_reporting_changes() {
        let app = |methods: &str| {
            emitted_symbols(&format!(
                r#"
                table 50100 "Batch API" {{
                    fields {{ field(1; Id; Integer) {{ }} }}
                    procedure "Run Batch"(Items: array[2] of Integer) begin end;
                }}
                codeunit 50101 "Batch API" {{ {methods} }}
            "#
            ))
        };
        let array = r#"procedure "Run Batch"(Items: array[2] of Integer) begin end;"#;
        let sibling = r#"procedure "Run Batch"(Items: Text): Boolean begin exit(true); end;"#;
        let baseline = app(&format!("{array} {sibling}"));
        let owner = baseline
            .iter()
            .find(|e| e.kind == ObjectKind::Codeunit)
            .unwrap();
        assert_eq!(owner.methods.len(), 2);
        assert!(owner
            .methods
            .iter()
            .any(|m| m.parameters[0].type_name == "array[2] of Integer"));
        assert!(baseline
            .iter()
            .any(|e| e.kind == ObjectKind::Table && e.methods.len() == 1));

        let compare = |replacement: &str| {
            let current = app(&format!(
                "{} {replacement}",
                sibling.replace("Run Batch", "RUN BATCH")
            ));
            analyze_breaking_changes_checked(&baseline, &current).unwrap()
        };
        assert!(compare(array).is_empty());
        for (replacement, kind, detail) in [
            (
                format!("local {array}"),
                BreakingChangeKind::ProcedureRemoved,
                "was removed",
            ),
            (
                array.replace("[2]", "[3]"),
                BreakingChangeKind::SignatureChanged,
                "array[3] of Integer",
            ),
            (
                array.replace("(Items", "(var Items"),
                BreakingChangeKind::SignatureChanged,
                "modifier changed",
            ),
            (
                array.replace(" begin end;", ": Boolean begin exit(true); end;"),
                BreakingChangeKind::ReturnTypeChanged,
                "Boolean",
            ),
        ] {
            let changes = compare(&replacement);
            assert_eq!(changes.len(), 1, "{changes:?}");
            let change = &changes[0];
            assert_eq!(change.kind, kind, "{changes:?}");
            assert!(change.is_breaking);
            assert_eq!(change.object_kind, ObjectKind::Codeunit);
            assert_eq!(change.member.as_deref(), Some("Run Batch"));
            assert!(
                change
                    .description
                    .contains("Run Batch(array[2] of Integer)"),
                "{changes:?}"
            );
            assert!(change.description.contains(detail), "{changes:?}");
        }
    }

    #[test]
    fn return_subtypes_use_al_identifier_equality() {
        let api = |name: &str| {
            make_codeunit(
                "API",
                vec![make_method(
                    "ReadEntry",
                    vec![],
                    Some(format!(r#"Record "{name}""#)),
                )],
            )
        };
        // Unicode lowercase conflates Kelvin sign and K, but AL distinguishes them.
        let changes = analyze_breaking_changes_checked(&[api("K")], &[api("K")]).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, BreakingChangeKind::ReturnTypeChanged);
        assert!(analyze_breaking_changes_checked(&[api("ς")], &[api("σ")])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn internal_owner_method_changes_do_not_report_public_removals() {
        let public = make_codeunit("API", vec![make_method("Run", vec![], None)]);
        let mut internal = public.clone();
        internal.properties.push(property("Access", "Internal"));
        let mut current = internal.clone();
        current.methods.clear();
        assert!(
            analyze_breaking_changes_checked(&[internal], std::slice::from_ref(&current))
                .unwrap()
                .is_empty()
        );
        let changes = analyze_breaking_changes_checked(&[public], &[current]).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, BreakingChangeKind::AccessReduced);
    }

    /// A table and a page that share a name (the normal setup table and page
    /// pattern) must not collide in a permission set. Both sides are emitted
    /// through al-emit, so the permission ids come from the real resolver.
    #[test]
    fn same_name_table_and_page_permissions_give_no_change() {
        let source = |extra: &str| {
            format!(
                r#"table 50200 "Setup" {{ fields {{ field(1; "Code"; Code[10]) {{ }} }} }}
page 50201 "Setup" {{ PageType = Card; SourceTable = "Setup"; }}
page 50203 "Other" {{ PageType = Card; }}
permissionset 50202 "Setup User"
{{
    Assignable = true;
    Permissions = tabledata "Setup" = RIMD, page "Setup" = X, page "Other" = X{extra};
}}
"#
            )
        };
        let baseline = emitted_symbols(&source(""));
        let current = emitted_symbols(&source(""));
        let changes = analyze_breaking_changes_checked(&baseline, &current)
            .expect("same-name table and page permissions are distinct targets");
        assert!(changes.is_empty(), "{changes:?}");
    }
}
