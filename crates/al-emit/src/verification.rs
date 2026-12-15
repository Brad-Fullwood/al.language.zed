//! Pure-Rust verification for the native `.app` build path.
//!
//! These checks deliberately live below the CLI/LSP surfaces so every native
//! build receives the same correctness gate without Microsoft AL tooling.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};

use al_symbols::model::{ObjectKind, SymbolEntry};
use serde::Serialize;

use crate::binding::{self, BindingSymbols, SYSTEM_FIELDS};
use crate::symbol_reference::version_key;
use crate::type_text::{TypeShape, TypeSubject};
use crate::{type_check, EmitObject, ExternalSymbols, SourceFile, SymbolRefMeta};
use al_types::app_json::{AppJson, Problem, ProblemKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VerificationSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationDiagnostic {
    pub file: String,
    /// One-based line/column values, matching compiler diagnostics.
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub severity: VerificationSeverity,
    pub code: &'static str,
    pub message: String,
}

impl VerificationDiagnostic {
    pub(crate) fn error(file: impl Into<String>, code: &'static str, message: String) -> Self {
        Self {
            file: file.into(),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            severity: VerificationSeverity::Error,
            code,
            message,
        }
    }

    fn error_for_object(object: &EmitObject, code: &'static str, message: String) -> Self {
        Self {
            file: object.source_file.clone(),
            line: object.source_range.start.line.saturating_add(1),
            column: object.source_range.start.character.saturating_add(1),
            end_line: object.source_range.end.line.saturating_add(1),
            end_column: object.source_range.end.character.saturating_add(1),
            severity: VerificationSeverity::Error,
            code,
            message,
        }
    }

    fn error_at_source_offset(
        object: &EmitObject,
        offset: usize,
        code: &'static str,
        message: String,
    ) -> Self {
        let prefix = &object.source_text[..offset.min(object.source_text.len())];
        let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32 + 1;
        let column = prefix
            .rsplit_once('\n')
            .map(|(_, tail)| tail.chars().count() as u32 + 1)
            .unwrap_or_else(|| prefix.chars().count() as u32 + 1);
        Self {
            file: object.source_file.clone(),
            line,
            column,
            end_line: line,
            end_column: column.saturating_add(1),
            severity: VerificationSeverity::Error,
            code,
            message,
        }
    }
}

/// The problems the manifest reader found, on `app.json`.
pub(crate) fn manifest_diagnostics(problems: Vec<Problem>) -> Vec<VerificationDiagnostic> {
    problems
        .into_iter()
        .map(|problem| {
            let mut diagnostic =
                VerificationDiagnostic::error("app.json", problem.code, problem.message);
            if problem.kind == ProblemKind::Warning {
                diagnostic.severity = VerificationSeverity::Warning;
            }
            diagnostic
        })
        .collect()
}

/// A report layout file that is not in the project, reported on the
/// report's `LayoutFile` line. It used to surface only when the package was
/// assembled, as one ALN0000 on `app.json` naming no report.
pub(crate) fn verify_layout_files(
    project_dir: &std::path::Path,
    objects: &[EmitObject],
    diagnostics: &mut Vec<VerificationDiagnostic>,
) {
    for object in objects {
        for layout in &object.report_layouts {
            let Some(file) = layout
                .properties
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case("LayoutFile"))
            else {
                continue;
            };
            // A path that leaves the project is refused when the package is
            // assembled; only look inside it here.
            let Ok(relative) =
                super::assemble::project_relative_resource_path(&file.value, "report layout")
            else {
                continue;
            };
            if project_dir.join(relative).is_file() {
                continue;
            }
            let offset = object
                .source_text
                .find(&file.value)
                .unwrap_or(object.source_text.len());
            diagnostics.push(VerificationDiagnostic::error_at_source_offset(
                object,
                offset,
                "ALN2501",
                format!(
                    "layout '{}' names file '{}', which is not in the project",
                    layout.name, file.value
                ),
            ));
        }
    }
}

pub(crate) fn verify_project_objects(
    app: &AppJson,
    objects: &[EmitObject],
    external: &ExternalSymbols,
) -> Vec<VerificationDiagnostic> {
    let mut diagnostics = Vec::new();
    verify_dependencies(app, external, &mut diagnostics);
    verify_object_identity(app, objects, &mut diagnostics);
    verify_metadata_name_collisions(objects, &mut diagnostics);
    verify_members(objects, &mut diagnostics);
    verify_page_change_contracts(objects, &mut diagnostics);
    verify_bindings(objects, external, &mut diagnostics);
    verify_permissions(objects, external, &mut diagnostics);
    verify_local_interface_contracts(objects, &mut diagnostics);
    verify_field_property_typos(objects, &mut diagnostics);
    verify_bodies(app, objects, external, &mut diagnostics);
    verify_local_event_contracts(objects, &mut diagnostics);
    diagnostics.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
            .then(a.code.cmp(b.code))
            .then(a.message.cmp(&b.message))
    });
    diagnostics
}

/// `DataClassification` is a singleton field property in the AL compiler
/// surface.  The grammar deliberately accepts arbitrary property identifiers
/// (so extensions can remain forward-compatible), therefore its partial
/// keyword catalogue must not be used as a global property allow-list.
/// We can still reject a misspelling inside this closed property family.
fn verify_field_property_typos(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    for object in objects {
        for field in &object.entry.fields {
            for property in &field.properties {
                let property_name = property.name.to_ascii_lowercase();
                if property_name.starts_with("dataclassification")
                    && property_name != "dataclassification"
                {
                    let offset = object
                        .source_text
                        .to_ascii_lowercase()
                        .find(&property_name)
                        .unwrap_or(0);
                    out.push(VerificationDiagnostic::error_at_source_offset(
                        object,
                        offset,
                        "ALN2405",
                        format!(
                            "field '{}' uses unknown property '{}'",
                            field.name, property.name
                        ),
                    ));
                }
            }
        }
    }
}

/// Bind and type the procedure and trigger bodies on one parsed tree per
/// object. `binding` reports undeclared names, `type_check` what the declared
/// types and the statements prove.
fn verify_bodies(
    app: &AppJson,
    objects: &[EmitObject],
    external: &ExternalSymbols,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let mut symbols = BindingSymbols::new();
    symbols.add_external(external);
    for object in objects {
        symbols.add_entry(&object.entry);
    }
    let mut project = type_check::Project::new(app, objects, external, &symbols);
    for object in objects {
        // `source_text` has only the object, so the symbols the rest of its
        // file defines are not there and another branch could be read.
        if object.file_defines_symbols {
            continue;
        }
        let text = &object.source_text;
        let parsed = al_syntax::AlParser::parse_quick_with_symbols(text, &app.preprocessor_symbols);
        let file = &object.source_file;
        out.extend(
            binding::bind_tree(&symbols, file, text, &parsed.tree)
                .into_iter()
                .filter_map(|diagnostic| project.settle_binding(text, diagnostic)),
        );
        type_check::check_tree(&mut project, file, text, &parsed.tree, out);
    }
}

fn added_control_names<'a>(
    controls: &'a [crate::symbol_extract::PageControl],
    names: &mut Vec<&'a str>,
) {
    for control in controls {
        if !control.name.trim().is_empty() {
            names.push(control.name.as_str());
        }
        added_control_names(&control.children, names);
    }
}

fn customization_tooltip_controls<'a>(
    controls: &'a [crate::symbol_extract::PageControl],
    names: &mut Vec<&'a str>,
) {
    for control in controls {
        if control
            .properties
            .iter()
            .any(|property| property.name.eq_ignore_ascii_case("ToolTip"))
        {
            names.push(control.name.as_str());
        }
        customization_tooltip_controls(&control.children, names);
    }
}

/// Verify page-extension/customization facts that are fully knowable from the
/// current project. Dependency packages expose base control symbols, but not
/// every source-level customization rule, so this pass deliberately checks
/// only conflicts among local changes and property restrictions proven by the
/// compiler differential.
fn verify_page_change_contracts(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    let mut additions: HashMap<(String, String), Vec<&EmitObject>> = HashMap::new();

    for object in objects.iter().filter(|object| {
        matches!(
            object.entry.kind,
            ObjectKind::PageExtension | ObjectKind::PageCustomization
        )
    }) {
        let target = object
            .entry
            .extends
            .as_deref()
            .unwrap_or_default()
            .unquote_identifier()
            .to_ascii_lowercase();
        for change in &object.control_changes {
            if change.kind.starts_with("add") {
                let mut names = Vec::new();
                added_control_names(&change.controls, &mut names);
                for name in names {
                    additions
                        .entry((target.clone(), name.to_ascii_lowercase()))
                        .or_default()
                        .push(object);
                }
            }

            if object.entry.kind == ObjectKind::PageCustomization {
                for property in &change.properties {
                    if property.name.eq_ignore_ascii_case("ToolTip") {
                        out.push(VerificationDiagnostic::error_for_object(
                            object,
                            "ALN2105",
                            format!(
                                "PageCustomization '{}' cannot set ToolTip on control '{}'",
                                object.entry.name, change.anchor
                            ),
                        ));
                    }
                }
                let mut controls = Vec::new();
                customization_tooltip_controls(&change.controls, &mut controls);
                for control in controls {
                    out.push(VerificationDiagnostic::error_for_object(
                        object,
                        "ALN2105",
                        format!(
                            "PageCustomization '{}' cannot set ToolTip on control '{}'",
                            object.entry.name, control
                        ),
                    ));
                }
            }
        }
    }

    for ((target, control), occurrences) in additions
        .into_iter()
        .filter(|(_, occurrences)| occurrences.len() > 1)
    {
        let mut reported = HashSet::new();
        for object in &occurrences {
            let identity = (*object as *const EmitObject) as usize;
            if !reported.insert(identity) {
                continue;
            }
            let others = occurrences
                .iter()
                .filter(|candidate| !std::ptr::eq::<EmitObject>(**candidate, *object))
                .map(|candidate| {
                    format!(
                        "{} '{}' in {}",
                        candidate.entry.kind, candidate.entry.name, candidate.source_file
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let detail = if others.is_empty() {
                "more than once in the same object".to_string()
            } else {
                format!("also added by {others}")
            };
            out.push(VerificationDiagnostic::error_for_object(
                object,
                "ALN2106",
                format!(
                    "{} '{}' adds control '{}' to page '{}' more than once ({detail})",
                    object.entry.kind, object.entry.name, control, target
                ),
            ));
        }
    }
}

fn verify_local_event_contracts(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    let mut publishers: HashMap<String, Vec<(&EmitObject, &al_symbols::model::MethodSymbol)>> =
        HashMap::new();
    for object in objects {
        for method in &object.entry.methods {
            if method.attributes.iter().any(|attribute| {
                matches!(
                    attribute.name.to_ascii_lowercase().as_str(),
                    "integrationevent"
                        | "businessevent"
                        | "internalevent"
                        | "externalbusinessevent"
                )
            }) {
                publishers
                    .entry(method.name.to_ascii_lowercase())
                    .or_default()
                    .push((object, method));
            }
        }
    }
    for object in objects {
        for method in &object.entry.methods {
            for attribute in method
                .attributes
                .iter()
                .filter(|attribute| attribute.name.eq_ignore_ascii_case("EventSubscriber"))
            {
                let Some(event_name) = attribute
                    .arguments
                    .get(2)
                    .map(|s| s.trim_matches(['\'', '"']).to_ascii_lowercase())
                else {
                    continue;
                };
                let Some(candidates) = publishers.get(&event_name) else {
                    // No local publisher: this may be a dependency publisher,
                    // whose source-free signature is a compatibility concern.
                    continue;
                };
                let selected: Vec<_> = candidates
                    .iter()
                    .filter(|(publisher, _)| {
                        attribute.arguments.get(1).is_some_and(|owner| {
                            owner
                                .to_ascii_lowercase()
                                .contains(&publisher.entry.name.to_ascii_lowercase())
                        })
                    })
                    .collect();
                if selected.is_empty() {
                    continue;
                }
                if selected.len() > 1 {
                    out.push(VerificationDiagnostic::error_for_object(
                        object,
                        "ALN2301",
                        format!(
                            "EventSubscriber procedure '{}' for '{}' is ambiguous between local publishers",
                            method.name, event_name
                        ),
                    ));
                    continue;
                }
                // A subscriber may declare fewer parameters than its publisher, so each
                // subscriber parameter must match a publisher parameter by name.
                // `Sender` is the publisher instance, not a declared parameter.
                let publisher = selected[0].1;
                let publisher_name = &selected[0].0.entry.name;
                for parameter in &method.parameters {
                    let name = parameter.name.unquote_identifier();
                    if name.eq_ignore_ascii_case("sender") {
                        continue;
                    }
                    let declared = publisher.parameters.iter().any(|candidate| {
                        candidate
                            .name
                            .unquote_identifier()
                            .eq_ignore_ascii_case(&name)
                    });
                    if !declared {
                        out.push(VerificationDiagnostic::error_for_object(
                            object,
                            "ALN2301",
                            format!(
                                "EventSubscriber procedure '{}' for '{}' has parameter '{}' that publisher '{}' does not declare",
                                method.name, event_name, parameter.name, publisher_name
                            ),
                        ));
                    }
                }
            }
        }
    }
}

fn permission_object_kind(object_type: &str) -> Option<ObjectKind> {
    match object_type.trim().to_ascii_lowercase().as_str() {
        "tabledata" | "table" => Some(ObjectKind::Table),
        "report" => Some(ObjectKind::Report),
        "codeunit" => Some(ObjectKind::Codeunit),
        "xmlport" => Some(ObjectKind::XmlPort),
        "page" => Some(ObjectKind::Page),
        "query" => Some(ObjectKind::Query),
        _ => None,
    }
}

fn verify_permissions(
    objects: &[EmitObject],
    external: &ExternalSymbols,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let mut available = external.object_kinds.clone();
    for object in objects {
        available.insert((object.entry.kind, object.entry.name.to_lowercase()));
    }

    for object in objects {
        for permission in &object.permissions {
            // `system` names no object, so there is no object to look up. Its flags
            // are still checked below.
            let system = permission.object_type.trim().eq_ignore_ascii_case("system");
            let kind = permission_object_kind(&permission.object_type);
            if kind.is_none() && !system {
                out.push(VerificationDiagnostic::error_for_object(
                    object,
                    "ALN2101",
                    format!(
                        "{} '{}' uses unsupported permission object type '{}'",
                        object.entry.kind, object.entry.name, permission.object_type
                    ),
                ));
                continue;
            }
            let flags = permission.permission.to_ascii_uppercase();
            let valid_flags = !flags.is_empty()
                && flags
                    .bytes()
                    .all(|flag| matches!(flag, b'R' | b'I' | b'M' | b'D' | b'X'))
                && flags.bytes().collect::<HashSet<_>>().len() == flags.len();
            if !valid_flags {
                out.push(VerificationDiagnostic::error_for_object(
                    object,
                    "ALN2102",
                    format!(
                        "{} '{}' has invalid permission flags '{}' for {} '{}'",
                        object.entry.kind,
                        object.entry.name,
                        permission.permission,
                        permission.object_type,
                        permission.object_name
                    ),
                ));
            }
            if let Some(kind) = kind {
                require_object(
                    &available,
                    kind,
                    &permission.object_name.unquote_identifier(),
                    object,
                    "ALN2103",
                    format!(
                        "{} '{}' grants permission to unknown {} '{}'",
                        object.entry.kind,
                        object.entry.name,
                        permission.object_type,
                        permission.object_name
                    ),
                    out,
                );
            }
        }
    }
}

fn verify_local_interface_contracts(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    let interfaces: HashMap<_, _> = objects
        .iter()
        .filter(|object| object.entry.kind == ObjectKind::Interface)
        .map(|object| (object.entry.name.to_ascii_lowercase(), object))
        .collect();

    for object in objects {
        // An enum names the codeunits that implement the interface for it. It
        // declares no methods itself.
        if object.entry.kind == ObjectKind::Enum {
            continue;
        }
        for interface_name in &object.entry.implements {
            let Some(interface) =
                interfaces.get(&interface_name.unquote_identifier().to_ascii_lowercase())
            else {
                // Dependency package method surfaces are not retained in the
                // lightweight resolver; existence itself is checked by ALN2002.
                continue;
            };
            for required in &interface.entry.methods {
                let required_signature = method_signature(required);
                if !object
                    .entry
                    .methods
                    .iter()
                    .any(|candidate| method_signature(candidate) == required_signature)
                {
                    out.push(VerificationDiagnostic::error_for_object(
                        object,
                        "ALN2104",
                        format!(
                            "{} '{}' implements interface '{}' but is missing procedure {}",
                            object.entry.kind,
                            object.entry.name,
                            interface.entry.name,
                            required_signature
                        ),
                    ));
                }
            }
        }
    }
}

fn method_signature(method: &al_symbols::model::MethodSymbol) -> String {
    format!(
        "{}({})",
        method.name.to_ascii_lowercase(),
        method
            .parameters
            .iter()
            .map(|parameter| parameter.type_name.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn verify_dependencies(
    app: &AppJson,
    external: &ExternalSymbols,
    out: &mut Vec<VerificationDiagnostic>,
) {
    for dependency in &app.dependencies {
        let al_types::app_json::Dependency {
            id,
            name,
            version: required,
            ..
        } = dependency;
        if !external.package_ids.contains(id) {
            out.push(VerificationDiagnostic::error(
                "app.json",
                "ALN1007",
                format!(
                    "Dependency '{name}' ({id}) is declared but no matching package was loaded from .alpackages"
                ),
            ));
        }
        // alc reports a loaded dependency below the required version as AL1022.
        // Both versions must parse, so an unknown version keeps this check silent.
        let loaded = external.package_versions.get(id).map_or("", String::as_str);
        if let (Some(required_key), Some(loaded_key)) = (version_key(required), version_key(loaded))
        {
            if loaded_key < required_key {
                out.push(VerificationDiagnostic::error(
                    "app.json",
                    "ALN1007",
                    format!(
                        "Dependency '{name}' ({id}) requires version {required} but the highest loaded package is {loaded}"
                    ),
                ));
            }
        }
    }
}

fn verify_object_identity(
    app: &AppJson,
    objects: &[EmitObject],
    out: &mut Vec<VerificationDiagnostic>,
) {
    let ranges = &app.id_ranges;
    let mut ids: HashMap<(ObjectKind, i32), Vec<&EmitObject>> = HashMap::new();
    let mut names: HashMap<(ObjectKind, String), Vec<&EmitObject>> = HashMap::new();
    for object in objects {
        if object.entry.id > 0 {
            ids.entry((object.entry.kind, object.entry.id))
                .or_default()
                .push(object);
            if !ranges.is_empty()
                && !ranges.iter().any(|(from, to)| {
                    i64::from(object.entry.id) >= *from && i64::from(object.entry.id) <= *to
                })
            {
                out.push(VerificationDiagnostic::error_for_object(
                    object,
                    "ALN1003",
                    format!(
                        "{} '{}' uses id {}, which is outside app.json idRanges",
                        object.entry.kind, object.entry.name, object.entry.id
                    ),
                ));
            }
        }
        names
            .entry((object.entry.kind, object.entry.name.to_lowercase()))
            .or_default()
            .push(object);
    }

    for ((_kind, id), group) in ids.into_iter().filter(|(_, group)| group.len() > 1) {
        for object in &group {
            let others = group
                .iter()
                .filter(|candidate| !std::ptr::eq::<EmitObject>(**candidate, *object))
                .map(|candidate| format!("'{}' in {}", candidate.entry.name, candidate.source_file))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(VerificationDiagnostic::error_for_object(
                object,
                "ALN1001",
                format!(
                    "Duplicate {} id {id} for '{}' (also declared in {others})",
                    object.entry.kind, object.entry.name
                ),
            ));
        }
    }
    for ((_kind, _name), group) in names.into_iter().filter(|(_, group)| group.len() > 1) {
        for object in &group {
            let others = group
                .iter()
                .filter(|candidate| !std::ptr::eq::<EmitObject>(**candidate, *object))
                .map(|candidate| candidate.source_file.clone())
                .collect::<Vec<_>>()
                .join(", ");
            out.push(VerificationDiagnostic::error_for_object(
                object,
                "ALN1002",
                format!(
                    "Duplicate {} name '{}' (also declared in {others})",
                    object.entry.kind, object.entry.name
                ),
            ));
        }
    }
}

/// Two objects whose names fold to the same `metadata_name` collide on their
/// archive path (`ProfileSymbolReferences/<meta>.json`, `addin/<meta>.zip`).
///
/// The whole-package duplicate-path check in `assemble_app` catches that, but
/// only as "multiple package parts resolve to the same archive path:
/// ProfileSymbolReferences/_rsbokslut.json" — an internal package path, with no
/// AL file, line, or object name to act on. Report it here, where both objects
/// are known.
fn verify_metadata_name_collisions(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    let mut folded: HashMap<(ObjectKind, String), Vec<&EmitObject>> = HashMap::new();
    for object in objects {
        if !matches!(
            object.entry.kind,
            ObjectKind::Profile | ObjectKind::ProfileExtension | ObjectKind::ControlAddIn
        ) {
            continue;
        }
        folded
            .entry((
                object.entry.kind,
                crate::symbol_reference::metadata_name(&object.entry.name),
            ))
            .or_default()
            .push(object);
    }
    for ((_kind, metadata), group) in folded.into_iter().filter(|(_, group)| group.len() > 1) {
        for object in &group {
            let others = group
                .iter()
                .filter(|candidate| !std::ptr::eq::<EmitObject>(**candidate, *object))
                .map(|candidate| format!("'{}' in {}", candidate.entry.name, candidate.source_file))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(VerificationDiagnostic::error_for_object(
                object,
                "ALN1008",
                format!(
                    "{} '{}' and {others} both resolve to the package name '{metadata}' \
                     (non-identifier characters become '_')",
                    object.entry.kind, object.entry.name
                ),
            ));
        }
    }
}

fn verify_members(objects: &[EmitObject], out: &mut Vec<VerificationDiagnostic>) {
    for object in objects {
        let entry = &object.entry;
        duplicate_values(
            entry
                .fields
                .iter()
                .map(|field| (field.id, field.name.as_str())),
            object,
            "field id",
            "ALN1101",
            out,
        );
        duplicate_names(
            entry.fields.iter().map(|field| field.name.as_str()),
            object,
            "field name",
            "ALN1102",
            out,
        );
        duplicate_values(
            entry
                .enum_values
                .iter()
                .map(|value| (value.ordinal, value.name.as_str())),
            object,
            "enum ordinal",
            "ALN1103",
            out,
        );
        duplicate_names(
            entry.enum_values.iter().map(|value| value.name.as_str()),
            object,
            "enum value name",
            "ALN1104",
            out,
        );

        let mut signatures: HashMap<String, Vec<String>> = HashMap::new();
        for method in &entry.methods {
            let signature = format!(
                "{}({})",
                method.name.to_lowercase(),
                method
                    .parameters
                    .iter()
                    .map(|parameter| TypeShape::parse(&parameter.type_name).overload_key())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            signatures
                .entry(signature)
                .or_default()
                .push(method_signature(method));

            let mut parameter_names = HashSet::new();
            for parameter in &method.parameters {
                if !parameter_names.insert(parameter.name.to_lowercase()) {
                    out.push(VerificationDiagnostic::error_for_object(
                        object,
                        "ALN1106",
                        format!(
                            "Procedure '{}' on {} '{}' declares parameter '{}' more than once",
                            method.name, entry.kind, entry.name, parameter.name
                        ),
                    ));
                }
            }
        }
        for methods in signatures.into_values().filter(|methods| methods.len() > 1) {
            out.push(VerificationDiagnostic::error_for_object(
                object,
                "ALN1105",
                format!(
                    "{} '{}' declares procedures whose parameter types do not tell them apart: {}",
                    entry.kind,
                    entry.name,
                    methods.join(", ")
                ),
            ));
        }

        if entry.kind == ObjectKind::Table {
            let fields: HashSet<String> = entry
                .fields
                .iter()
                .map(|field| field.name.to_lowercase())
                .collect();
            for key in entry.keys.iter().chain(object.field_groups.iter()) {
                for field in &key.field_names {
                    // SYSTEM_FIELDS (binding.rs) lists the system fields every table has.
                    let system = SYSTEM_FIELDS.contains(&field.to_ascii_lowercase().as_str());
                    if !fields.contains(&field.to_lowercase()) && !system {
                        out.push(VerificationDiagnostic::error_for_object(
                            object,
                            "ALN1107",
                            format!(
                                "{} '{}' references unknown field '{}' in key/field group '{}'",
                                entry.kind, entry.name, field, key.name
                            ),
                        ));
                    }
                }
            }
        }
    }
}

fn duplicate_values<'a>(
    values: impl Iterator<Item = (i32, &'a str)>,
    object: &EmitObject,
    label: &str,
    code: &'static str,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let mut groups: HashMap<i32, Vec<&str>> = HashMap::new();
    for (value, name) in values {
        groups.entry(value).or_default().push(name);
    }
    for (value, names) in groups.into_iter().filter(|(_, names)| names.len() > 1) {
        out.push(VerificationDiagnostic::error_for_object(
            object,
            code,
            format!(
                "{} '{}' has duplicate {label} {value}: {}",
                object.entry.kind,
                object.entry.name,
                names.join(", ")
            ),
        ));
    }
}

fn duplicate_names<'a>(
    values: impl Iterator<Item = &'a str>,
    object: &EmitObject,
    label: &str,
    code: &'static str,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let mut names = HashSet::new();
    for name in values {
        if !names.insert(name.to_lowercase()) {
            out.push(VerificationDiagnostic::error_for_object(
                object,
                code,
                format!(
                    "{} '{}' declares duplicate {label} '{}'",
                    object.entry.kind, object.entry.name, name
                ),
            ));
        }
    }
}

fn verify_bindings(
    objects: &[EmitObject],
    external: &ExternalSymbols,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let mut available = external.object_kinds.clone();
    for object in objects {
        available.insert((object.entry.kind, object.entry.name.to_lowercase()));
    }

    for object in objects {
        let entry = &object.entry;
        if let (Some(base_kind), Some(target)) = (entry.kind.base_kind(), entry.extends.as_deref())
        {
            require_object(
                &available,
                base_kind,
                target,
                object,
                "ALN2001",
                format!(
                    "{} '{}' extends {} '{}', but that target was not found in the project or .alpackages",
                    entry.kind, entry.name, base_kind, target
                ),
                out,
            );
        }
        for interface in &entry.implements {
            require_object(
                &available,
                ObjectKind::Interface,
                &interface.unquote_identifier(),
                object,
                "ALN2002",
                format!(
                    "{} '{}' implements interface '{}', but it was not found in the project or .alpackages",
                    entry.kind, entry.name, interface
                ),
                out,
            );
        }
        verify_entry_types(entry, object, &available, out);
        verify_property_binding(entry, object, &available, out);
    }
}

fn verify_entry_types(
    entry: &SymbolEntry,
    object: &EmitObject,
    available: &HashSet<(ObjectKind, String)>,
    out: &mut Vec<VerificationDiagnostic>,
) {
    for field in &entry.fields {
        verify_type(&field.type_name, object, available, out);
    }
    for variable in &entry.variables {
        verify_type(&variable.type_name, object, available, out);
    }
    for method in &entry.methods {
        if let Some(return_type) = &method.return_type {
            verify_type(return_type, object, available, out);
        }
        for parameter in &method.parameters {
            verify_type(&parameter.type_name, object, available, out);
        }
    }
}

fn verify_type(
    type_name: &str,
    object: &EmitObject,
    available: &HashSet<(ObjectKind, String)>,
    out: &mut Vec<VerificationDiagnostic>,
) {
    verify_type_shape(&TypeShape::parse(type_name), object, available, out);
}

fn verify_type_shape(
    shape: &TypeShape,
    object: &EmitObject,
    available: &HashSet<(ObjectKind, String)>,
    out: &mut Vec<VerificationDiagnostic>,
) {
    for argument in &shape.arguments {
        verify_type_shape(argument, object, available, out);
    }
    // An object named by its id is not in `available`, which holds names.
    let Some(subtype) = shape
        .subject
        .as_ref()
        .and_then(TypeSubject::object_name)
        .filter(|name| !name.is_empty())
    else {
        return;
    };
    let base = shape.keyword();
    let kind = match base.to_ascii_lowercase().as_str() {
        "record" => ObjectKind::Table,
        "page" | "testpage" => ObjectKind::Page,
        "codeunit" => ObjectKind::Codeunit,
        "report" => ObjectKind::Report,
        "xmlport" => ObjectKind::XmlPort,
        "query" => ObjectKind::Query,
        "enum" => ObjectKind::Enum,
        "interface" => ObjectKind::Interface,
        _ => return,
    };
    require_object(
        available,
        kind,
        subtype,
        object,
        "ALN2003",
        format!(
            "{} '{}' references unknown type {} '{}'",
            object.entry.kind, object.entry.name, base, subtype
        ),
        out,
    );
}

fn verify_property_binding(
    entry: &SymbolEntry,
    object: &EmitObject,
    available: &HashSet<(ObjectKind, String)>,
    out: &mut Vec<VerificationDiagnostic>,
) {
    let Some(source_table) = entry
        .properties
        .iter()
        .find(|property| property.name.eq_ignore_ascii_case("SourceTable"))
        .map(|property| property.value.unquote_identifier())
        .filter(|value| !value.is_empty() && value.parse::<i32>().is_err())
    else {
        return;
    };
    require_object(
        available,
        ObjectKind::Table,
        &source_table,
        object,
        "ALN2004",
        format!(
            "{} '{}' has SourceTable '{}', but that table was not found in the project or .alpackages",
            entry.kind, entry.name, source_table
        ),
        out,
    );
}

fn require_object(
    available: &HashSet<(ObjectKind, String)>,
    kind: ObjectKind,
    name: &str,
    object: &EmitObject,
    code: &'static str,
    message: String,
    out: &mut Vec<VerificationDiagnostic>,
) {
    if !available.contains(&(kind, name.to_lowercase())) {
        out.push(VerificationDiagnostic::error_for_object(
            object, code, message,
        ));
    }
}

pub(crate) fn verify_artifact(
    bytes: &[u8],
    expected_sources: &[SourceFile],
    expected_meta: &SymbolRefMeta,
) -> Vec<VerificationDiagnostic> {
    let contents = match al_symbols::app_inspect::list_app_entries(bytes) {
        Ok(contents) => contents,
        Err(error) => {
            return vec![VerificationDiagnostic::error(
                "<artifact>",
                "ALN3001",
                format!("Emitted artifact could not be reopened: {error}"),
            )];
        }
    };
    let names: HashSet<&str> = contents
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let mut diagnostics = Vec::new();
    if names.len() != contents.entries.len() {
        diagnostics.push(VerificationDiagnostic::error(
            "<artifact>",
            "ALN3006",
            "Emitted artifact contains duplicate archive entry names".to_string(),
        ));
    }
    for required in [
        "NavxManifest.xml",
        "SymbolReference.json",
        "[Content_Types].xml",
        "DocComments.xml",
        "MediaIdListing.xml",
    ] {
        if !names.contains(required) {
            diagnostics.push(VerificationDiagnostic::error(
                "<artifact>",
                "ALN3002",
                format!("Emitted artifact is missing required entry {required}"),
            ));
        } else if contents
            .entries
            .iter()
            .any(|entry| entry.name == required && entry.size == 0)
        {
            diagnostics.push(VerificationDiagnostic::error(
                "<artifact>",
                "ALN3002",
                format!("Emitted artifact entry {required} is empty"),
            ));
        }
    }

    let actual_sources: HashSet<&str> = contents
        .entries
        .iter()
        // A resource folder can hold AL files too.
        .filter(|entry| {
            entry.name.starts_with("src/") && entry.name.to_ascii_lowercase().ends_with(".al")
        })
        .map(|entry| entry.name.as_str())
        .collect();
    let expected_sources: HashSet<&str> = expected_sources
        .iter()
        .map(|source| source.archive_path.as_str())
        .collect();
    if actual_sources != expected_sources {
        diagnostics.push(VerificationDiagnostic::error(
            "<artifact>",
            "ALN3003",
            format!(
                "Emitted AL source entries differ from the verified source snapshot (actual: {}; expected: {})",
                sorted_names(&actual_sources).join(", "),
                sorted_names(&expected_sources).join(", ")
            ),
        ));
    }

    match al_symbols::app_reader::read_app_bytes(bytes) {
        Ok(package) => {
            let actual_id = package.app_id.trim_matches(['{', '}']);
            let expected_id = expected_meta.app_id.trim_matches(['{', '}']);
            if !actual_id.eq_ignore_ascii_case(expected_id)
                || package.name != expected_meta.name
                || package.publisher != expected_meta.publisher
                || package.version != expected_meta.version
            {
                diagnostics.push(VerificationDiagnostic::error(
                    "<artifact>",
                    "ALN3005",
                    format!(
                        "Emitted package identity does not match app.json (got {} / {} / {} / {}; expected {} / {} / {} / {})",
                        package.app_id,
                        package.publisher,
                        package.name,
                        package.version,
                        expected_meta.app_id,
                        expected_meta.publisher,
                        expected_meta.name,
                        expected_meta.version
                    ),
                ));
            }
        }
        Err(error) => diagnostics.push(VerificationDiagnostic::error(
            "<artifact>",
            "ALN3004",
            format!("Emitted manifest or SymbolReference.json failed to parse: {error}"),
        )),
    }
    diagnostics
}

fn sorted_names<'a>(names: &HashSet<&'a str>) -> Vec<&'a str> {
    let mut names: Vec<_> = names.iter().copied().collect();
    names.sort_unstable();
    names
}
