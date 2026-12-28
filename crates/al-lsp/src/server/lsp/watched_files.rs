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
            // Include sources published since staging. A deletion stages no disk read.
            let explicit: HashSet<_> = staged.iter().map(|change| &change.path).collect();
            let paths: Vec<_> = workspace
                .file_index
                .files
                .iter()
                .filter(|file| {
                    in_removed(file.key())
                        && !explicit.contains(file.key())
                        && watched
                            .get(file.key())
                            .is_none_or(|version| *version <= number)
                })
                .map(|file| file.key().clone())
                .collect();
            for path in paths {
                watched.insert(path.clone(), number);
                staged.push(StagedDiskChange::read(workspace, path, true));
            }
        }
        staged.retain(|change| {
            if let Some(manifest) = self.inferred.get(&change.path) {
                return watched.get(manifest) == Some(&number)
                    && watched
                        .get(&change.path)
                        .is_none_or(|version| *version <= number)
                    && change.is_current(workspace);
            }
            watched.get(&change.path) == Some(&number)
        });
        self.selected_removed
            .is_some_and(|path| watched.get(&path) == Some(&number))
    }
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
        // The parent checks above already rule out traversal and symlinked directories.
        let Some(first) = path
            .parent()
            .and_then(|dir| dir.strip_prefix(parent).ok())
            .and_then(|dir| dir.iter().next())
        else {
            return false; // Loose files at the workspace root.
        };
        let child = parent.join(first);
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
    if members.values().any(|member| *member) {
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
