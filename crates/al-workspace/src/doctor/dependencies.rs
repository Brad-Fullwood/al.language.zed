//! Advisory checks on the selected project's direct, explicit dependencies.
//! The analysis graph depends on al-workspace, so use its underlying manifest
//! reader and version comparison here without traversing the graph again.
use std::collections::BTreeSet;

use al_project::project::{load_app_manifest, AlProject};
use al_symbols::{app_reader::read_app_manifest_file, model::version_at_least};
use al_types::app_json::normalized_guid;
use serde::Serialize;

use crate::Workspace;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyIssue {
    app_id: String,
    name: String,
    required_version: String,
    available_versions: Vec<String>,
    status: &'static str,
    advice: String,
}

fn identity(id: &str) -> Option<String> {
    normalized_guid(id).filter(|id| id != "00000000-0000-0000-0000-000000000000")
}

// version_at_least also accepts equal non-numeric strings. They cannot
// establish a minimum, even when both manifests contain the same typo.
fn numeric(version: &str) -> bool {
    version.split('.').count() <= 4
        && version
            .split('.')
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()) && part.parse::<i32>().is_ok())
}

pub(super) fn issues(workspace: &Workspace, project: &AlProject) -> Vec<DependencyIssue> {
    if project.app_json.dependencies.is_empty() {
        return Vec::new();
    }

    // Only consider source apps in this index. A parent directory may contain
    // unrelated workspaces, and a sibling's package cache is private to it.
    let roots: BTreeSet<_> = workspace
        .file_index
        .files
        .iter()
        .filter_map(|file| workspace.file_index.app_root_for(file.key()))
        .filter(|root| *root != project.root)
        .collect();
    let siblings: Vec<_> = roots
        .iter()
        .filter_map(|root| load_app_manifest(root).ok())
        .filter_map(|app| Some((identity(&app.id)?, app.version)))
        .collect();

    let failed: BTreeSet<_> = workspace
        .package_load_failures
        .read()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .map(|failure| failure.path.clone())
        .collect();
    let mut packages = Vec::new();
    let mut unidentified = None;
    // The project already applied the configured cache, extra folder order,
    // trust checks and filename selection. Read each selected manifest once.
    for path in &project.packages {
        let manifest = read_app_manifest_file(path).ok();
        if let Some((id, version)) =
            manifest.and_then(|app| Some((identity(&app.app_id)?, app.version)))
        {
            packages.push((id, version, failed.contains(path)));
        } else {
            unidentified.get_or_insert(path);
        }
    }

    let mut issues = Vec::new();
    for dep in &project.app_json.dependencies {
        let id = identity(&dep.id);
        let matches = |candidate: &str| id.as_deref() == Some(candidate);
        let local: Vec<_> = siblings.iter().filter(|(app, _)| matches(app)).collect();
        let valid = id.is_some() && numeric(&dep.version);
        if valid
            && local.len() == 1
            && numeric(&local[0].1)
            && version_at_least(&local[0].1, &dep.version)
        {
            continue;
        }
        let mut versions = Vec::new();
        let mut usable = Vec::new();
        for (app, version, failed) in &packages {
            if matches(app) {
                versions.push(version.clone());
                if !failed && numeric(version) {
                    usable.push(version.as_str());
                }
            }
        }
        // The loader already chooses the newest build. Only report a tie at
        // the top, where package order determines which copy supplies symbols.
        let newest = usable
            .iter()
            .copied()
            .reduce(|a, b| if version_at_least(a, b) { a } else { b });
        let (status, advice) = if !valid {
            (
                "unresolved",
                "Check the dependency ID and numeric minimum version in app.json.".into(),
            )
        } else if local.len() > 1 {
            (
                "ambiguous",
                "Multiple indexed projects declare this app ID. Check their app.json files.".into(),
            )
        } else if let Some(best) = newest.filter(|v| version_at_least(v, &dep.version)) {
            if usable.iter().filter(|v| version_at_least(v, best)).count() == 1 {
                continue;
            }
            (
                "ambiguous",
                format!("Several packages share version {best}. Check their order in the symbol folders."),
            )
        } else if usable.len() != versions.len() {
            (
                "unresolved",
                "Check the matching package version and symbol load errors with al-explorer diag."
                    .into(),
            )
        } else if local.iter().any(|(_, v)| !numeric(v)) {
            (
                "unresolved",
                "Check the sibling project's version in app.json.".into(),
            )
        } else if let Some(path) = unidentified {
            (
                "unresolved",
                format!(
                    "A package could not be identified. Check the manifest in {}.",
                    path.display()
                ),
            )
        } else if versions.is_empty() && local.is_empty() {
            (
                "missing",
                format!(
                    "Check the app ID, {} and configured appLocalFolderPaths.",
                    project.packages_dir.display()
                ),
            )
        } else {
            (
                "incompatible",
                "Update the app or its symbols to at least the required version.".into(),
            )
        };
        versions.extend(local.into_iter().map(|(_, v)| v.clone()));
        issues.push(DependencyIssue {
            app_id: dep.id.clone(),
            name: dep.name.clone(),
            required_version: dep.version.clone(),
            available_versions: versions,
            status,
            advice,
        });
    }
    issues
}
