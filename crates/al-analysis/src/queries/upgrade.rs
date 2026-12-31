//! Upgrade impact analysis with migration hints.

use al_syntax::IdentifierText;
use serde::Serialize;

use super::breaking_changes::{
    analyze_breaking_changes, analyze_breaking_changes_checked, BreakingChange, BreakingChangeKind,
};
use al_symbols::SymbolEntry;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpgradeIssueKind {
    BreakingChange,
    DataMigration,
    ObsoleteSymbol,
    NewPermission,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeIssue {
    pub kind: UpgradeIssueKind,
    pub object: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    pub description: String,
    pub migration_hint: String,
    /// Severity: "error", "warning", "info".
    pub severity: String,
}

pub fn upgrade_report(baseline: &[SymbolEntry], current: &[SymbolEntry]) -> Vec<UpgradeIssue> {
    build_upgrade_report(
        analyze_breaking_changes(baseline, current),
        baseline,
        current,
    )
}

pub fn upgrade_report_checked(
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
) -> Result<Vec<UpgradeIssue>, String> {
    let breaking = analyze_breaking_changes_checked(baseline, current)?;
    Ok(build_upgrade_report(breaking, baseline, current))
}

fn build_upgrade_report(
    breaking: Vec<BreakingChange>,
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
) -> Vec<UpgradeIssue> {
    let mut issues = Vec::new();
    for change in breaking {
        let issue = breaking_change_to_upgrade_issue(change);
        issues.push(issue);
    }

    detect_obsolete_transitions(baseline, current, &mut issues);
    detect_new_permissions(baseline, current, &mut issues);
    issues.sort_by(|left, right| {
        left.object
            .identifier_key()
            .cmp(&right.object.identifier_key())
            .then_with(|| left.member.cmp(&right.member))
            .then_with(|| left.description.cmp(&right.description))
    });
    issues
}

fn breaking_change_to_upgrade_issue(change: BreakingChange) -> UpgradeIssue {
    // Severity follows `is_breaking`: a change that no dependent app has to
    // react to is a warning, everything else an error.
    let severity_for = |change: &BreakingChange| {
        if change.is_breaking {
            "error".to_string()
        } else {
            "warning".to_string()
        }
    };
    let (migration_hint, severity) = match &change.kind {
        BreakingChangeKind::ObjectRemoved => (
            format!("Remove all references to '{}' and its dependent code.", change.object),
            "error".to_string(),
        ),
        BreakingChangeKind::ProcedureRemoved => (
            format!(
                "Replace calls to '{}' with an alternative or remove the calling code.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            "error".to_string(),
        ),
        BreakingChangeKind::SignatureChanged => (
            format!(
                "Update all callers of '{}' to match the new signature.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            severity_for(&change),
        ),
        BreakingChangeKind::ParameterRenamed => (
            format!(
                "No caller has to change: AL calls are positional, so the name of parameter in '{}' is not part of the call contract.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            severity_for(&change),
        ),
        BreakingChangeKind::ReturnTypeChanged => (
            "Update code that uses the return value to handle the new type.".to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::FieldRemoved => (
            format!(
                "Run upgrade codeunit to migrate data from '{}' and update all code that references it.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            "error".to_string(),
        ),
        BreakingChangeKind::EnumValueRemoved => (
            format!(
                "Replace usage of enum value '{}' with a valid alternative.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            "error".to_string(),
        ),
        BreakingChangeKind::ObjectIdChanged => (
            "Restore the published object ID or provide a replacement object and migrate references."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::NamespaceChanged => (
            "Preserve the published namespace or update every dependent app and publish a coordinated major upgrade."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::BaseObjectChanged
        | BreakingChangeKind::InterfaceRemoved
        | BreakingChangeKind::AccessReduced => (
            "Restore the previous public contract or update and recompile all dependent apps."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::FieldRenamed | BreakingChangeKind::FieldIdChanged => (
            "Add upgrade code that preserves existing table data and update all field references."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::FieldTypeChanged => (
            format!(
                "Convert the stored data for '{}' in an upgrade codeunit, on OnUpgradePerCompany or OnUpgradePerDatabase, and update every reference to the field.",
                change.member.as_deref().unwrap_or("(unknown)")
            ),
            "error".to_string(),
        ),
        BreakingChangeKind::EnumValueOrdinalChanged => (
            "Restore the published enum ordinal; persisted enum values use ordinals, not display names."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::PermissionReduced => (
            "Review dependent runtime flows and restore required permission flags or provide an explicit replacement permission set."
                .to_string(),
            "error".to_string(),
        ),
        BreakingChangeKind::KeyRemoved | BreakingChangeKind::KeyFieldsChanged => (
            "Restore the published key, or plan a data upgrade: a key's field list is the record identity every dependent Get() relies on."
                .to_string(),
            severity_for(&change),
        ),
        BreakingChangeKind::ControlRemoved => (
            "Restore the control or update every pageextension that targets it with addafter, addbefore or modify."
                .to_string(),
            severity_for(&change),
        ),
    };

    UpgradeIssue {
        kind: UpgradeIssueKind::BreakingChange,
        object: change.object,
        member: change.member,
        description: change.description,
        migration_hint,
        severity,
    }
}

fn surface_key(entry: &SymbolEntry) -> (String, String, String) {
    (
        entry.kind.to_string().to_ascii_lowercase(),
        entry.namespace.identifier_key(),
        entry.name.identifier_key(),
    )
}

fn property<'a>(properties: &'a [al_symbols::PropertyValue], name: &str) -> Option<&'a str> {
    properties
        .iter()
        .find(|property| property.name.eq_ignore_ascii_case(name))
        .map(|property| property.value.trim().trim_matches(['\'', '"']))
}

fn obsolete_rank(properties: &[al_symbols::PropertyValue]) -> u8 {
    match property(properties, "ObsoleteState")
        .unwrap_or("No")
        .to_ascii_lowercase()
        .as_str()
    {
        "pending" => 1,
        "removed" => 2,
        _ => 0,
    }
}

fn obsolete_label(properties: &[al_symbols::PropertyValue]) -> &'static str {
    match obsolete_rank(properties) {
        1 => "Pending",
        2 => "Removed",
        _ => "No",
    }
}

fn detect_obsolete_transitions(
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
    issues: &mut Vec<UpgradeIssue>,
) {
    let baseline_map: std::collections::HashMap<_, _> = baseline
        .iter()
        .filter(|entry| !entry.synthetic)
        .map(|entry| (surface_key(entry), entry))
        .collect();
    for current_entry in current.iter().filter(|entry| !entry.synthetic) {
        let Some(old_entry) = baseline_map.get(&surface_key(current_entry)) else {
            continue;
        };
        if obsolete_rank(&current_entry.properties) > obsolete_rank(&old_entry.properties) {
            issues.push(UpgradeIssue {
                kind: UpgradeIssueKind::ObsoleteSymbol,
                object: current_entry.name.clone(),
                member: None,
                description: format!(
                    "Object '{}' ObsoleteState advanced from {} to {}",
                    current_entry.name,
                    obsolete_label(&old_entry.properties),
                    obsolete_label(&current_entry.properties)
                ),
                migration_hint: property(&current_entry.properties, "ObsoleteReason")
                    .map(|reason| format!("Migrate callers before removal: {reason}"))
                    .unwrap_or_else(|| {
                        "Migrate callers to the documented replacement before removal.".to_string()
                    }),
                severity: if obsolete_rank(&current_entry.properties) >= 2 {
                    "error".to_string()
                } else {
                    "warning".to_string()
                },
            });
        }

        for field in &current_entry.fields {
            let Some(old_field) = old_entry
                .fields
                .iter()
                .find(|old_field| old_field.id == field.id)
                .or_else(|| {
                    old_entry
                        .fields
                        .iter()
                        .find(|old_field| old_field.name.is_identifier(&field.name))
                })
            else {
                continue;
            };
            if obsolete_rank(&field.properties) > obsolete_rank(&old_field.properties) {
                issues.push(UpgradeIssue {
                    kind: UpgradeIssueKind::ObsoleteSymbol,
                    object: current_entry.name.clone(),
                    member: Some(field.name.clone()),
                    description: format!(
                        "Field '{}.{}' ObsoleteState advanced from {} to {}",
                        current_entry.name,
                        field.name,
                        obsolete_label(&old_field.properties),
                        obsolete_label(&field.properties)
                    ),
                    migration_hint: property(&field.properties, "ObsoleteReason")
                        .map(|reason| format!("Migrate stored data and callers: {reason}"))
                        .unwrap_or_else(|| {
                            "Migrate stored data and callers before field removal.".to_string()
                        }),
                    severity: if obsolete_rank(&field.properties) >= 2 {
                        "error".to_string()
                    } else {
                        "warning".to_string()
                    },
                });
            }
        }

        for method in current_entry
            .methods
            .iter()
            .filter(|method| !method.is_local && !method.is_internal)
        {
            let newly_obsolete = method
                .attributes
                .iter()
                .any(|attribute| attribute.name.eq_ignore_ascii_case("Obsolete"))
                && !old_entry.methods.iter().any(|old_method| {
                    same_method_contract(old_method, method)
                        && old_method
                            .attributes
                            .iter()
                            .any(|attribute| attribute.name.eq_ignore_ascii_case("Obsolete"))
                });
            if newly_obsolete {
                issues.push(UpgradeIssue {
                    kind: UpgradeIssueKind::ObsoleteSymbol,
                    object: current_entry.name.clone(),
                    member: Some(method.name.clone()),
                    description: format!(
                        "Procedure '{}.{}' became obsolete",
                        current_entry.name, method.name
                    ),
                    migration_hint: method
                        .attributes
                        .iter()
                        .find(|attribute| attribute.name.eq_ignore_ascii_case("Obsolete"))
                        .and_then(|attribute| attribute.arguments.first())
                        .map(|reason| {
                            format!(
                                "Migrate callers before removal: {}",
                                reason.trim_matches('\'')
                            )
                        })
                        .unwrap_or_else(|| {
                            "Migrate callers to the documented replacement before removal."
                                .to_string()
                        }),
                    severity: "warning".to_string(),
                });
            }
        }
    }
}

fn detect_new_permissions(
    baseline: &[SymbolEntry],
    current: &[SymbolEntry],
    issues: &mut Vec<UpgradeIssue>,
) {
    let baseline_map: std::collections::HashMap<_, _> = baseline
        .iter()
        .filter(|entry| !entry.synthetic)
        .map(|entry| (surface_key(entry), entry))
        .collect();
    for current_entry in current.iter().filter(|entry| {
        !entry.synthetic
            && matches!(
                entry.kind,
                al_symbols::ObjectKind::PermissionSet
                    | al_symbols::ObjectKind::PermissionSetExtension
            )
    }) {
        let baseline_entry = baseline_map.get(&surface_key(current_entry));
        // A brand-new permission set adds every one of its grants, and a set
        // over 200 tables then buried the fact that matters (a new set exists)
        // under 200 identical rows.
        let Some(baseline_entry) = baseline_entry else {
            if current_entry.permissions.is_empty() {
                continue;
            }
            issues.push(UpgradeIssue {
                kind: UpgradeIssueKind::NewPermission,
                object: current_entry.name.clone(),
                member: None,
                description: format!(
                    "New permission set '{}' grants {} permissions",
                    current_entry.name,
                    current_entry.permissions.len()
                ),
                migration_hint:
                    "Review the whole set against least-privilege and AppSource policy before publishing."
                        .to_string(),
                severity: "warning".to_string(),
            });
            continue;
        };
        let old_permissions = baseline_entry.permissions.as_slice();
        for permission in &current_entry.permissions {
            let old_value = old_permissions
                .iter()
                .find(|old| {
                    old.permission_object == permission.permission_object
                        && old.object_id == permission.object_id
                })
                .map_or(0, |old| old.value);
            let added = permission.value & !old_value;
            if added == 0 {
                continue;
            }
            issues.push(UpgradeIssue {
                kind: UpgradeIssueKind::NewPermission,
                object: current_entry.name.clone(),
                member: Some(format!(
                    "{}:{}",
                    permission.permission_object, permission.object_id
                )),
                description: format!(
                    "Permission set '{}' adds mask {} for object kind {} ID {}",
                    current_entry.name, added, permission.permission_object, permission.object_id
                ),
                migration_hint:
                    "Review the added privilege against least-privilege and AppSource policy."
                        .to_string(),
                severity: "warning".to_string(),
            });
        }
    }
}

fn same_method_contract(
    baseline: &al_symbols::MethodSymbol,
    current: &al_symbols::MethodSymbol,
) -> bool {
    baseline.name.is_identifier(&current.name)
        && baseline.parameters.len() == current.parameters.len()
        && baseline
            .parameters
            .iter()
            .zip(&current.parameters)
            .all(|(baseline, current)| {
                baseline
                    .type_name
                    .unquote_identifier()
                    .eq_ignore_ascii_case(&current.type_name.unquote_identifier())
                    && baseline.is_var == current.is_var
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::{
        AttributeSymbol, FieldSymbol, MethodSymbol, ObjectKind, ParameterSymbol, PermissionSymbol,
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

    fn property(name: &str, value: &str) -> PropertyValue {
        PropertyValue {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    fn method(name: &str, type_name: &str, obsolete: bool) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: vec![ParameterSymbol {
                name: "Value".to_string(),
                type_name: type_name.to_string(),
                is_var: false,
            }],
            return_type: None,
            attributes: obsolete
                .then(|| AttributeSymbol {
                    name: "Obsolete".to_string(),
                    arguments: vec!["'Use replacement'".to_string(), "'27.0'".to_string()],
                })
                .into_iter()
                .collect(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    #[test]
    fn upgrade_report_on_removed_object() {
        let baseline = vec![make_codeunit("Legacy CU", vec![])];
        let current: Vec<SymbolEntry> = vec![];

        let issues = upgrade_report(&baseline, &current);
        assert!(
            issues
                .iter()
                .any(|i| i.object == "Legacy CU" && i.kind == UpgradeIssueKind::BreakingChange),
            "Should detect removed object as upgrade issue: {:?}",
            issues
        );
    }

    #[test]
    fn upgrade_report_empty_on_identical() {
        let cu = make_codeunit("My CU", vec![]);
        let baseline = std::slice::from_ref(&cu);
        let issues = upgrade_report(baseline, baseline);
        assert!(issues.is_empty(), "No issues for identical versions");
    }

    #[test]
    fn field_type_change_triggers_data_migration() {
        let old_table = SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "Amount".to_string(),
                type_name: "Integer".to_string(),
                properties: vec![],
            }],
            ..Default::default()
        };

        let new_table = SymbolEntry {
            fields: vec![al_symbols::FieldSymbol {
                id: 1,
                name: "Amount".to_string(),
                type_name: "Decimal".to_string(),
                properties: vec![],
            }],
            ..old_table.clone()
        };

        let issues = upgrade_report(&[old_table], &[new_table]);
        // One change, one issue: the breaking-change arm carries the upgrade
        // trigger hint that a second, separate data-migration pass used to
        // repeat almost word for word.
        let migration: Vec<&UpgradeIssue> = issues
            .iter()
            .filter(|i| i.member.as_deref() == Some("Amount"))
            .collect();
        assert_eq!(migration.len(), 1, "{issues:?}");
        assert!(
            migration[0].migration_hint.contains("OnUpgradePerCompany"),
            "{:?}",
            migration[0]
        );
    }

    #[test]
    fn obsolete_internal_overloads_do_not_generate_upgrade_warnings() {
        let app = |internal_obsolete, public_obsolete| {
            let mut internal = method("Process", "Integer", internal_obsolete);
            internal.is_internal = true;
            [make_codeunit(
                "Batch",
                vec![internal, method("Process", "Text", public_obsolete)],
            )]
        };
        let baseline = app(false, false);
        let hidden = upgrade_report_checked(&baseline, &app(true, false)).unwrap();
        assert!(hidden.is_empty(), "{hidden:?}");

        let mixed = upgrade_report_checked(&baseline, &app(true, true)).unwrap();
        assert_eq!(mixed.len(), 1, "{mixed:?}");
        assert_eq!(mixed[0].kind, UpgradeIssueKind::ObsoleteSymbol);
        assert_eq!(mixed[0].member.as_deref(), Some("Process"));
    }

    #[test]
    fn reports_object_field_and_correct_overload_obsolete_transitions() {
        let baseline = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50100,
            name: "Published Table".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "Legacy Field".to_string(),
                type_name: "Text".to_string(),
                properties: Vec::new(),
            }],
            methods: vec![
                method("Process", "Integer", false),
                method("Process", "Text", true),
            ],
            ..Default::default()
        };
        let current = SymbolEntry {
            properties: vec![
                property("ObsoleteState", "Pending"),
                property("ObsoleteReason", "Use Current Table"),
            ],
            fields: vec![FieldSymbol {
                id: 1,
                name: "Legacy Field".to_string(),
                type_name: "Text".to_string(),
                properties: vec![
                    property("ObsoleteState", "Pending"),
                    property("ObsoleteReason", "Use Current Field"),
                ],
            }],
            methods: vec![
                method("Process", "Integer", true),
                method("Process", "Text", true),
            ],
            ..baseline.clone()
        };

        let issues = upgrade_report_checked(&[baseline], &[current]).expect("valid surface");
        let obsolete: Vec<_> = issues
            .iter()
            .filter(|issue| issue.kind == UpgradeIssueKind::ObsoleteSymbol)
            .collect();
        assert_eq!(
            obsolete.len(),
            3,
            "object, field, and one overload: {issues:?}"
        );
        assert_eq!(
            obsolete
                .iter()
                .filter(|issue| issue.member.as_deref() == Some("Process"))
                .count(),
            1,
            "only the Integer overload became obsolete: {issues:?}"
        );
    }

    #[test]
    fn reports_only_new_permission_bits() {
        let baseline = SymbolEntry {
            kind: ObjectKind::PermissionSet,
            id: 50100,
            name: "Runtime Access".to_string(),
            permissions: vec![PermissionSymbol {
                permission_object: 5,
                object_id: 80,
                value: 1,
            }],
            ..Default::default()
        };
        let current = SymbolEntry {
            permissions: vec![PermissionSymbol {
                permission_object: 5,
                object_id: 80,
                value: 17,
            }],
            ..baseline.clone()
        };

        let issues = upgrade_report_checked(&[baseline], &[current]).expect("valid surface");
        let permission = issues
            .iter()
            .find(|issue| issue.kind == UpgradeIssueKind::NewPermission)
            .expect("execute bit addition must be reported");
        assert!(permission.description.contains("mask 16"), "{permission:?}");
    }

    #[test]
    fn namespace_move_does_not_compare_unrelated_table_storage() {
        let baseline = SymbolEntry {
            kind: ObjectKind::Table,
            id: 50100,
            name: "Shared Name".to_string(),
            namespace: "Contoso.Legacy".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "Amount".to_string(),
                type_name: "Integer".to_string(),
                properties: Vec::new(),
            }],
            ..Default::default()
        };
        let current = SymbolEntry {
            namespace: "Contoso.Current".to_string(),
            fields: vec![FieldSymbol {
                id: 1,
                name: "Amount".to_string(),
                type_name: "Decimal".to_string(),
                properties: Vec::new(),
            }],
            ..baseline.clone()
        };

        let issues = upgrade_report_checked(&[baseline], &[current]).expect("valid surface");
        assert!(
            issues
                .iter()
                .any(|issue| issue.description.contains("moved from namespace")),
            "namespace move must remain breaking: {issues:?}"
        );
        assert!(
            !issues
                .iter()
                .any(|issue| issue.kind == UpgradeIssueKind::DataMigration),
            "different namespace identities must not be compared as one table: {issues:?}"
        );
    }

    #[test]
    fn checked_upgrade_rejects_duplicate_surface_identity() {
        let duplicate = make_codeunit("Duplicate", Vec::new());
        let error = upgrade_report_checked(&[duplicate.clone(), duplicate], &[])
            .expect_err("ambiguous baseline must fail");
        assert!(error.contains("duplicate public identity"), "{error}");
    }
}
