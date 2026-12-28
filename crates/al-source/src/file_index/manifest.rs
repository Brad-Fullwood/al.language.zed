//! A manifest save can change the active branch of every source in one app.
//! A disk scan would overwrite unsaved tabs. Stage parses from the indexed
//! buffers, and keep the same path and metadata when publishing them.

use super::{AppIdentity, FileDeclarations, FileIndex};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type IndexedParse = Arc<(String, tree_sitter::Tree)>;

pub struct StagedManifest {
    dir: PathBuf,
    identity: Option<AppIdentity>,
    parses: HashMap<PathBuf, Branch>,
}

struct Branch {
    previous: IndexedParse,
    tree: tree_sitter::Tree,
    declarations: FileDeclarations,
}

impl FileIndex {
    /// Called on the watcher's blocking worker, before the generation lock.
    pub fn stage_manifest(&self, path: &Path) -> Option<StagedManifest> {
        if path.file_name()? != "app.json" {
            return None;
        }
        let dir = path.parent()?;
        let previous = self.apps.get(dir).map(|v| v.value().clone());
        // Unlike a first scan, a partial save must leave the previous
        // identity in place. A missing file really does remove it.
        let identity =
            match al_types::regular_file::read_regular_text_file(path, super::MAX_APP_JSON_BYTES)
                .ok()?
            {
                Some(text) => Some(AppIdentity::parse(&text)?),
                None => None,
            };
        if identity == previous {
            return None;
        }

        let mut parses = HashMap::new();
        if let (Some(before), Some(after)) = (&previous, &identity) {
            if before.preprocessor_symbols != after.preprocessor_symbols {
                for (file, previous) in self.manifest_sources(dir, false) {
                    let tree = al_syntax::AlParser::parse_editor_tree(
                        &previous.0,
                        &after.preprocessor_symbols,
                        None,
                    );
                    let declarations = FileDeclarations::collect(&tree, &previous.0);
                    parses.insert(
                        file,
                        Branch {
                            previous,
                            tree,
                            declarations,
                        },
                    );
                }
            }
        }
        Some(StagedManifest {
            dir: dir.to_owned(),
            identity,
            parses,
        })
    }

    /// Snapshot entries before parsing or writing. A new or removed manifest
    /// can also change ownership of files that have no directives.
    fn manifest_sources(
        &self,
        dir: &Path,
        ownership_changed: bool,
    ) -> Vec<(PathBuf, IndexedParse)> {
        self.file_trees
            .iter()
            .filter(|item| {
                item.key().starts_with(dir)
                    && (ownership_changed
                        || (item.value().0.contains('#')
                            && self.app_root_for(item.key()).as_deref() == Some(dir)))
            })
            .map(|item| (item.key().clone(), Arc::clone(item.value())))
            .collect()
    }

    /// Apply one current watcher event under the generation write guard.
    pub fn apply_manifest(&self, change: StagedManifest) -> bool {
        let StagedManifest {
            dir,
            identity,
            mut parses,
        } = change;
        let dir = dir.as_path();
        let previous = self.apps.get(dir).map(|app| app.value().clone());
        if previous == identity {
            return false;
        }
        let ownership_changed = previous.is_some() != identity.is_some();
        let symbols_changed = previous.as_ref().map(|a| &a.preprocessor_symbols)
            != identity.as_ref().map(|a| &a.preprocessor_symbols);
        if let Some(app) = identity {
            self.apps.insert(dir.to_owned(), app);
        } else {
            self.apps.remove(dir);
        }
        if ownership_changed {
            self.dir_app_root.retain(|path, _| !path.starts_with(dir));
        }
        if !symbols_changed {
            return true;
        }
        for (file, current) in self.manifest_sources(dir, ownership_changed) {
            if let Some(branch) = parses
                .remove(&file)
                .filter(|b| Arc::ptr_eq(&b.previous, &current))
            {
                self.publish_declarations(
                    file,
                    current.0.clone(),
                    &branch.tree,
                    branch.declarations,
                );
            } else {
                // An edit during staging wins. A new app boundary also needs
                // a fresh owner lookup before this file can be indexed.
                let symbols = self.preprocessor_symbols_for(&file);
                let tree = if current.0.contains('#') {
                    al_syntax::AlParser::parse_editor_tree(&current.0, &symbols, None)
                } else {
                    current.1.clone()
                };
                self.add_file_with_tree(file, current.0.clone(), tree);
            }
        }
        true
    }
}
