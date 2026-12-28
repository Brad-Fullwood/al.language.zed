//! Match the source scope of stage_project_indexes on the watcher's blocking worker.
use al_source::file_index::{
    collect_al_files, is_scanned_manifest, is_scanned_path, ScanError, MAX_AL_FILE_BYTES,
    MAX_WORKSPACE_FILES, MAX_WORKSPACE_SOURCE_BYTES,
};
use al_workspace::StagedDiskChange;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

type Events = Vec<(PathBuf, bool)>;

#[derive(Default)]
pub(super) struct Membership {
    pub(super) bounded: bool,
    // The manifest that caused each implicit source addition or removal.
    inferred: HashMap<PathBuf, PathBuf>,
    removed: Vec<PathBuf>,
    selected_removed: Option<PathBuf>,
}

impl Membership {
    /// Register before reading. A newer batch removes its registration on
    /// completion, so a missing entry at publication must also lose.
    pub(super) fn register_inferred(&self, server: &super::AlServer, number: u64) {
        if self.inferred.is_empty() {
            return;
        }
        let mut watched = server
            .watched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (path, manifest) in &self.inferred {
            // Cancellation may already have dropped the manifest registration.
            if watched.1.get(manifest) == Some(&number) {
                watched
                    .1
                    .entry(path.clone())
                    .and_modify(|v| *v = (*v).max(number))
                    .or_insert(number);
            }
        }
    }

    /// A valid source notification can arrive after the app returns but
    /// before its manifest notification. Recheck on the blocking publisher
    /// before taking the watcher mutex so that restore cannot be undone.
    pub(super) fn discard_restored(&mut self, staged: &mut Vec<StagedDiskChange>) {
        self.removed.retain(|manifest| {
            let Some(child) = manifest.parent() else {
                return false;
            };
            if child
                .parent()
                .is_some_and(|parent| is_scanned_manifest(parent, manifest))
                && al_project::project::load_app_manifest(child).is_ok()
            {
                staged.retain(|change| &change.path != manifest);
                return false;
            }
            true
        });
    }

    /// A manifest removal supersedes older reads under the same app, even
    /// for newly created files that were not indexed when removal started.
    pub(super) fn retain_current(
        self,
        staged: &mut Vec<StagedDiskChange>,
        workspace: &al_workspace::Workspace,
        watched: &mut HashMap<PathBuf, u64>,
        number: u64,
    ) -> bool {
        staged.retain(|change| {
            watched.get(&change.path) == Some(&number)
                && self.inferred.get(&change.path).is_none_or(|manifest| {
                    watched.get(manifest) == Some(&number) && change.is_current(workspace)
                })
        });
        let removed = self
            .removed
            .into_iter()
            .filter(|manifest| watched.get(manifest) == Some(&number))
            .filter_map(|manifest| manifest.parent().map(Path::to_owned))
            .collect::<HashSet<_>>();
        if !removed.is_empty() {
            let in_removed = |path: &Path| path.ancestors().any(|dir| removed.contains(dir));
            watched.retain(|path, version| *version >= number || !in_removed(path));
            // Publishing the manifest first changes ownership and invalidates
            // staged removals. The standard stale-read fallback would then
            // read these excluded sources back from disk. Stage fresh deletes
            // under the lock and publish them before any manifest.
            staged.retain(|change| !in_removed(&change.path) || is_manifest(&change.path));
            let paths: Vec<_> = workspace
                .file_index
                .files
                .iter()
                // A newer source registration may be filtered out. Do not
                // let it veto the removal or overwrite its version.
                .filter(|file| in_removed(file.key()))
                .map(|file| file.key().clone())
                .collect();
            let mut deletes = Vec::with_capacity(paths.len() + staged.len());
            for path in paths {
                deletes.push(StagedDiskChange::read(workspace, path, true));
            }
            deletes.append(staged);
            *staged = deletes;
        }
        self.selected_removed
            .is_some_and(|path| watched.get(&path) == Some(&number))
    }
}

/// Match initialize_workspace's fallback only for an absent URI.
pub(super) fn workspace_root(uri: Option<&super::Url>) -> Option<PathBuf> {
    match uri {
        Some(uri) => uri.to_file_path().ok(),
        None => std::env::current_dir().ok(),
    }
}

fn child_root(parent: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.parent()?.strip_prefix(parent).ok()?;
    Some(parent.join(relative.iter().next()?))
}

/// A closed overlay can become disk text only if startup would index it.
pub(super) fn restore_in_scope(
    project: Option<&Path>,
    workspace: Option<&Path>,
    folders: Option<&[PathBuf]>,
    path: &Path,
) -> bool {
    if let Some(folders) = folders {
        return folders.iter().any(|root| is_scanned_path(root, path));
    }
    let (Some(root), Some(parent)) = (project, workspace) else {
        return true;
    };
    if root.parent() != Some(parent) {
        return true;
    }
    is_scanned_path(parent, path)
        && child_root(parent, path).is_some_and(|child| {
            child == root || al_project::project::load_app_manifest(&child).is_ok()
        })
}

pub(super) fn filter(
    state: &al_workspace::Workspace,
    project: Option<&Path>,
    workspace: Option<&Path>,
    folders: Option<&[PathBuf]>,
    events: &mut Events,
) -> Result<Membership, ScanError> {
    let mut membership = Membership::default();
    if let Some(folders) = folders {
        membership.bounded = true;
        // The selected manifest may be above the explicit source folders.
        // Rediscover through the original root, subject to the same watcher
        // version check as a selected sibling removal.
        membership.selected_removed =
            project
                .map(|root| root.join("app.json"))
                .filter(|manifest| {
                    events
                        .iter()
                        .any(|(path, deleted)| *deleted && path == manifest)
                });
        events.retain(|(path, _)| {
            folders.iter().any(|root| {
                is_scanned_path(root, path)
                    || is_scanned_manifest(root, path)
                    || enclosing_manifest(root, path)
            })
        });
        check_events(state, events, &[], Some(folders))?;
        return Ok(membership);
    }
    let Some(root) = project.or(workspace) else {
        events.clear();
        return Ok(membership);
    };
    let Some(parent) = workspace.filter(|dir| root.parent() == Some(*dir)) else {
        events.retain(|(path, _)| is_scanned_path(root, path) || is_scanned_manifest(root, path));
        return Ok(membership);
    };

    membership.bounded = true;
    let mut members = HashMap::new();
    let mut manifests = Vec::new();
    events.retain(|(path, deleted)| {
        if !is_scanned_path(parent, path) && !is_scanned_manifest(parent, path) {
            return false;
        }
        let Some(child) = child_root(parent, path) else {
            return false; // Loose files at the workspace root.
        };
        if child == root {
            if *deleted && path == &root.join("app.json") {
                membership.selected_removed = Some(path.clone());
            }
            return true;
        }
        let member = *members
            .entry(child.clone())
            .or_insert_with(|| al_project::project::load_app_manifest(&child).is_ok());
        if path == &child.join("app.json") {
            if member {
                manifests.push((child, path.clone()));
            } else {
                membership.removed.push(path.clone());
            }
            return true;
        }
        member || (*deleted && state.file_index.files.contains_key(path))
    });

    // A full al.reindex rediscovers the command project in directory order.
    // Instead reconcile just the notified sibling, through the same staged
    // changes and open-document checks as individual source notifications.
    if !manifests.is_empty() {
        let explicit: HashSet<_> = events.iter().map(|(path, _)| path).collect();
        let mut additions = Vec::new();
        for (child, manifest) in manifests {
            for path in collect_al_files(&child)? {
                if explicit.contains(&path) {
                    continue;
                }
                if additions.len() >= MAX_WORKSPACE_FILES {
                    return Err(ScanError::FileLimit {
                        limit: MAX_WORKSPACE_FILES,
                    });
                }
                membership.inferred.insert(path.clone(), manifest.clone());
                additions.push((path, false));
            }
        }
        events.extend(additions);
    }
    check_events(state, events, &membership.removed, None)?;
    Ok(membership)
}

// An explicit source folder may start below its app.json. Its settings
// affect the folder, but its other sources remain out of scope. Check the
// directories in between so creation and removal work even with a cached owner.
fn enclosing_manifest(root: &Path, path: &Path) -> bool {
    is_manifest(path)
        && path.parent().is_some_and(|dir| {
            root.starts_with(dir)
                && !root
                    .ancestors()
                    .take_while(|ancestor| *ancestor != dir)
                    .any(|ancestor| ancestor.join("app.json").is_file())
        })
}

fn check_events(
    workspace: &al_workspace::Workspace,
    events: &Events,
    removed: &[PathBuf],
    folders: Option<&[PathBuf]>,
) -> Result<(), ScanError> {
    if events
        .iter()
        .any(|(path, deleted)| !*deleted && !is_manifest(path))
    {
        let sizes = events
            .iter()
            .map(|(path, deleted)| {
                let bytes = if *deleted || is_manifest(path) {
                    None
                } else {
                    Some(
                        std::fs::symlink_metadata(path)
                            .ok()
                            .filter(|meta| meta.is_file() && meta.len() <= MAX_AL_FILE_BYTES)
                            .map_or(0, |meta| meta.len()),
                    )
                };
                (path.as_path(), bytes)
            })
            .collect();
        check_limits(workspace, sizes, removed, folders)?;
    }
    Ok(())
}

fn is_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "app.json")
}

/// Preflight cannot see intervening publications or which removals will
/// be suppressed by open overlays. Budget only the surviving source changes.
pub(super) fn check_publication(
    workspace: &al_workspace::Workspace,
    staged: &mut [StagedDiskChange],
    folders: Option<&[PathBuf]>,
) -> Result<(), ScanError> {
    // Ownership changes can invalidate reads, triggering a disk reread.
    staged.sort_by_key(|change| is_manifest(&change.path));
    let sizes = staged
        .iter_mut()
        .take_while(|change| !is_manifest(&change.path))
        .map(|change| {
            let bytes = change.projected_source_bytes(workspace).map(|n| n as u64);
            (change.path.as_path(), bytes)
        })
        .collect();
    check_limits(workspace, sizes, &[], folders)
}

fn check_limits(
    workspace: &al_workspace::Workspace,
    sizes: HashMap<&Path, Option<u64>>,
    removed: &[PathBuf],
    folders: Option<&[PathBuf]>,
) -> Result<(), ScanError> {
    if !sizes.values().any(Option::is_some) {
        return Ok(());
    }
    let mut count = 0usize;
    let mut size = 0u64;
    let removed: HashSet<_> = removed.iter().filter_map(|path| path.parent()).collect();
    // Only open overlays can introduce paths that a scan would skip. Check
    // their parents (including symlinks) without statting every saved file.
    let transient: HashSet<_> = folders
        .map(|roots| {
            workspace
                .documents
                .open_uris()
                .into_iter()
                .filter_map(|uri| uri.to_file_path().ok())
                .filter(|path| !roots.iter().any(|root| is_scanned_path(root, path)))
                .collect()
        })
        .unwrap_or_default();
    for file in workspace.file_index.files.iter() {
        if !sizes.contains_key(file.key().as_path())
            && !transient.contains(file.key())
            && (removed.is_empty() || !file.key().ancestors().any(|dir| removed.contains(dir)))
        {
            count += 1;
            size += file.value().len() as u64;
        }
    }
    for bytes in sizes.into_values().flatten() {
        count += 1;
        size += bytes;
    }
    if count > MAX_WORKSPACE_FILES {
        return Err(ScanError::FileLimit {
            limit: MAX_WORKSPACE_FILES,
        });
    }
    if size > MAX_WORKSPACE_SOURCE_BYTES {
        return Err(ScanError::WorkspaceTooLarge {
            size,
            limit: MAX_WORKSPACE_SOURCE_BYTES,
        });
    }
    Ok(())
}
