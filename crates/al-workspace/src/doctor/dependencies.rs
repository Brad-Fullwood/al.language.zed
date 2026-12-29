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

impl std::fmt::Display for DependencyIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let available = if self.available_versions.is_empty() {
            "none identified".into()
        } else {
            self.available_versions.join(", ")
        };
        write!(
            f,
            "{} ({}) {}. Requires >= {}, available {available}. {}",
            self.name, self.app_id, self.status, self.required_version, self.advice
        )
    }
}

// Validate syntax only. SymbolPackage::satisfies_dependency compares the
// original ID spelling case-insensitively, including braces and hyphens.
fn valid_id(id: &str) -> bool {
    normalized_guid(id).is_some_and(|id| id != "00000000-0000-0000-0000-000000000000")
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
        .filter(|app| valid_id(&app.id))
        .map(|app| (app.id, app.version))
        .collect();

    let failed: BTreeSet<_> = workspace
        .package_load_failures
        .read()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .map(|failure| failure.path.clone())
        .collect();
    let loaded = workspace
        .package_info
        .read()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    let mut packages = Vec::new();
    let mut unidentified = None;
    // The project already applied the configured cache, extra folder order,
    // trust checks and filename selection. Read each selected manifest once.
    for path in &project.packages {
        let manifest = read_app_manifest_file(path).ok();
        if let Some(app) = manifest.filter(|app| valid_id(&app.app_id)) {
            packages.push((app.app_id, app.version, path));
        } else {
            unidentified.get_or_insert(path);
        }
    }

    let mut issues = Vec::new();
    for dep in &project.app_json.dependencies {
        let matches = |candidate: &str| dep.id.eq_ignore_ascii_case(candidate);
        let local: Vec<_> = siblings.iter().filter(|(app, _)| matches(app)).collect();
        let valid = valid_id(&dep.id) && numeric(&dep.version);
        if valid
            && local.len() == 1
            && numeric(&local[0].1)
            && version_at_least(&local[0].1, &dep.version)
        {
            continue;
        }
        let candidates: Vec<_> = packages.iter().filter(|(app, _, _)| matches(app)).collect();
        let mut versions: Vec<_> = candidates.iter().map(|(_, v, _)| v.clone()).collect();
        // The loader keeps the first incomparable version. Never infer its
        // winner from a sorted or filtered list of on-disk versions.
        let winner = loaded.iter().find(|pkg| matches(&pkg.app_id));
        let selected = winner.and_then(|pkg| {
            candidates
                .iter()
                .find(|(_, v, path)| *v == pkg.version && !failed.contains(*path))
        });
        // A working copy takes precedence. If it is too old, distinguish a
        // failed update from a cache containing only older versions.
        let blocking_failure = candidates
            .iter()
            .filter(|(_, _, path)| failed.contains(*path))
            .filter(|(_, v, _)| {
                selected.is_none_or(|(_, loaded, _)| {
                    numeric(loaded)
                        && !version_at_least(loaded, &dep.version)
                        && (!numeric(v) || version_at_least(v, &dep.version))
                })
            })
            .min_by_key(|(_, v, _)| !numeric(v) || !version_at_least(v, &dep.version));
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
        } else if let Some((_, _, path)) = blocking_failure {
            (
                "unresolved",
                format!(
                    "Could not load symbols from {}. Check or replace this package.",
                    path.display()
                ),
            )
        } else if let Some((_, version, path)) = selected {
            if !numeric(version) {
                (
                    "unresolved",
                    format!(
                        "Loaded version {version} from {} is not numeric. Check its manifest.",
                        path.display()
                    ),
                )
            } else if !version_at_least(version, &dep.version) {
                (
                    "incompatible",
                    format!(
                        "Loaded {version} from {}. Update its symbols to meet the minimum.",
                        path.display()
                    ),
                )
            } else {
                let tied = candidates
                    .iter()
                    .filter(|(_, v, path)| {
                        !failed.contains(*path)
                            && version_at_least(v, version)
                            && version_at_least(version, v)
                    })
                    .count();
                if tied == 1 {
                    continue;
                }
                ("ambiguous",format!("Several packages share version {version}. {} comes first. Check the symbol folder order.",path.display()))
            }
        } else if let Some((_, _, path)) = candidates.first() {
            (
                "unresolved",
                format!(
                    "No matching indexed version for {}. Check the package and reload the project.",
                    path.display()
                ),
            )
        } else if winner.is_some() {
            (
                "unresolved",
                "The indexed package is no longer in the selected folders. Reload the project."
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
