//! Document requests share source overlays, but package lookup belongs to the
//! nearest app. Never replace the command project's index to serve a request.
use super::{internal_error, workspace, AlServer, Arc, Result, Url, Workspace};
use al_project::project::{
    load_app_manifest, package_folders_fingerprint, project_files_fingerprint, AlProject,
};
use al_symbols::SymbolIndex;
use std::collections::HashMap;
use std::path::PathBuf;

struct View {
    stamp: (u64, u64),
    files: workspace::PackageFiles,
    workspace: Arc<Workspace>,
}

#[derive(Default)]
pub(super) struct DocumentProjects {
    revision: u64,
    roots: HashMap<PathBuf, View>,
}

impl AlServer {
    pub(super) async fn document_workspace(&self, uri: &Url) -> Result<Option<Arc<Workspace>>> {
        let main = &self.workspace;
        let primary = main.project.read().await.as_ref().map(|p| p.root.clone());
        let folders = self.init_controls.source_folders.get();
        let Ok(path) = uri.to_file_path() else {
            return Ok(folders.is_none().then(|| Arc::clone(main)));
        };
        let Some(root) = main.file_index.app_root_for(&path) else {
            // A loose file among several roots cannot inherit whichever app
            // happened to appear first in initialize.
            let single = folders.is_none()
                && (primary.as_ref().is_none_or(|root| path.starts_with(root))
                    || al_workspace::is_virtual_package_file(&path));
            return Ok(single.then(|| Arc::clone(main)));
        };
        let is_primary = primary.as_ref() == Some(&root);
        if is_primary && folders.is_none() {
            return Ok(Some(Arc::clone(main)));
        }
        // An open overlay alone is not permission to scan an arbitrary app.
        let in_scope = is_primary
            || if let Some(folders) = folders {
                folders.iter().any(|folder| path.starts_with(folder))
            } else {
                let base = self
                    .root_uri
                    .read()
                    .await
                    .as_ref()
                    .and_then(|uri| uri.to_file_path().ok());
                base.is_some_and(|base| path.starts_with(&base) && root.starts_with(base))
            };
        if !in_scope {
            return Ok(primary.is_none().then(|| Arc::clone(main)));
        }

        let config = main.config.read().await.clone();
        let main = Arc::clone(main);
        let controls = Arc::clone(&self.init_controls);
        let mut projects = Arc::clone(&self.document_projects).lock_owned().await;
        let build = controls.index_build.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _build = build;
            projects.resolve(&main, &controls, root, config)
        })
        .await
        .map_err(|error| internal_error(format!("document package worker failed: {error}")))
    }
}

impl DocumentProjects {
    fn resolve(
        &mut self,
        main: &Arc<Workspace>,
        controls: &workspace::InitControls,
        root: PathBuf,
        config: al_project::config::AlConfig,
    ) -> Option<Arc<Workspace>> {
        let revision = main.package_revision();
        if self.revision != revision {
            // Only the primary index can be replaced in place. Other views
            // still have to pass their own manifest and folder stamps below.
            self.roots
                .retain(|_, view| !Arc::ptr_eq(&view.workspace.symbols, &main.symbols));
            self.revision = revision;
        }
        // The standard folder stamp watches replacement as well as
        // additions. Source edits never invalidate a package selection.
        let stamp = (
            project_files_fingerprint(&root),
            package_folders_fingerprint(&root, &config),
        );
        if let Some(view) = self.roots.get(&root).filter(|v| v.stamp == stamp) {
            return Some(Arc::clone(&view.workspace));
        }
        // find_project can fall through to a sibling on a bad manifest.
        // Once ownership is known, only that exact manifest is valid.
        let mut project = AlProject {
            app_json: load_app_manifest(&root).ok()?,
            root: root.clone(),
            packages_dir: PathBuf::new(),
            packages: Vec::new(),
            server_configs: Vec::new(),
            launch_config_error: None,
        };
        project.apply_symbol_settings(&config).ok()?;
        let files = workspace::package_files(&project.packages)?;
        let shared_primary = controls
            .primary_packages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(generation, known)| *generation == revision && *known == files);
        let reusable = if shared_primary {
            Some(main)
        } else {
            self.roots
                .values()
                .find(|v| v.files == files)
                .map(|v| &v.workspace)
        };
        let (symbols, info, failures) = if let Some(existing) = reusable {
            (
                Arc::clone(&existing.symbols),
                existing.package_info.read().ok()?.clone(),
                existing.package_load_failures.read().ok()?.clone(),
            )
        } else {
            let symbols = Arc::new(SymbolIndex::new());
            let cache = al_symbols::cache::SymbolCache::default_location();
            let (loaded, failures) =
                symbols.load_packages_cached_lenient(&project.packages, &cache);
            for failure in &failures {
                tracing::warn!(path = %failure.path.display(), error = %failure.message, "skipping unreadable document dependency");
            }
            symbols.load_runtime_enums();
            (
                symbols,
                loaded.iter().map(al_workspace::PackageInfo::from).collect(),
                failures,
            )
        };
        let view = Arc::new(main.project_view(project, symbols, config));
        view.replace_package_info(info, failures);
        self.roots.insert(
            root,
            View {
                stamp,
                files,
                workspace: Arc::clone(&view),
            },
        );
        Some(view)
    }
}
