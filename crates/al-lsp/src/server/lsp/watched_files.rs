//! Match the source scope of stage_project_indexes on the watcher's blocking worker.
use al_source::file_index::{
    collect_al_files, is_scanned_manifest, is_scanned_path, FileIndex, ScanError,
    MAX_AL_FILE_BYTES, MAX_WORKSPACE_FILES, MAX_WORKSPACE_SOURCE_BYTES,
};
use al_workspace::StagedDiskChange;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

type Events = Vec<(PathBuf, bool)>;

#[derive(Default)]
pub(super) struct Membership {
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

    /// A manifest removal supersedes older reads under the same app, even
    /// for newly created files that were not indexed when removal started.
    pub(super) fn retain_current(
        self,
        staged: &mut Vec<StagedDiskChange>,
        workspace: &al_workspace::Workspace,
        watched: &mut HashMap<PathBuf, u64>,
        number: u64,
    ) -> bool {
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
            staged.retain(|change| {
                !in_removed(&change.path)
                    || change
                        .path
                        .file_name()
                        .is_some_and(|name| name == "app.json")
            });
            let paths: Vec<_> = workspace
                .file_index
                .files
                .iter()
                .filter(|file| {
                    in_removed(file.key())
                        && watched
                            .get(file.key())
                            .is_none_or(|version| *version <= number)
                })
                .map(|file| file.key().clone())
                .collect();
            let mut deletes = Vec::with_capacity(paths.len() + staged.len());
            for path in paths {
                watched.insert(path.clone(), number);
                deletes.push(StagedDiskChange::read(workspace, path, true));
            }
            deletes.append(staged);
            *staged = deletes;
        }
        staged.retain(|change| {
            watched.get(&change.path) == Some(&number)
                && self.inferred.get(&change.path).is_none_or(|manifest| {
                    watched.get(manifest) == Some(&number) && change.is_current(workspace)
                })
        });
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
    path: &Path,
) -> bool {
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
    index: &FileIndex,
    project: Option<&Path>,
    workspace: Option<&Path>,
    events: &mut Events,
) -> Result<Membership, ScanError> {
    let mut membership = Membership::default();
    let Some(root) = project.or(workspace) else {
        events.clear();
        return Ok(membership);
    };
    let Some(parent) = workspace.filter(|dir| root.parent() == Some(*dir)) else {
        events.retain(|(path, _)| is_scanned_path(root, path) || is_scanned_manifest(root, path));
        return Ok(membership);
    };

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
        member || (*deleted && index.files.contains_key(path))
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
    if events
        .iter()
        .any(|(path, deleted)| !deleted && path.file_name().is_some_and(|name| name != "app.json"))
    {
        check_limits(index, events, &membership.removed)?;
    }
    Ok(membership)
}

// stage_disk_changes bounds individual reads. Unlike a scan it has no
// workspace budget, so check the projected sibling batch before parsing.
fn check_limits(
    index: &FileIndex,
    events: &[(PathBuf, bool)],
    removed: &[PathBuf],
) -> Result<(), ScanError> {
    let mut count = 0usize;
    let mut size = 0u64;
    let replacing: HashSet<_> = events.iter().map(|(path, _)| path).collect();
    let removed: HashSet<_> = removed.iter().filter_map(|path| path.parent()).collect();
    for file in index.files.iter() {
        if !replacing.contains(file.key())
            && (removed.is_empty() || !file.key().ancestors().any(|dir| removed.contains(dir)))
        {
            count += 1;
            size += file.value().len() as u64;
        }
    }
    for (path, deleted) in events {
        if *deleted || path.file_name().is_some_and(|name| name == "app.json") {
            continue;
        }
        count += 1;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.is_file() && meta.len() <= MAX_AL_FILE_BYTES {
                size += meta.len();
            }
        }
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
