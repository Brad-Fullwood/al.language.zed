//! Document requests share source overlays, but package lookup belongs to the
//! nearest app. Never replace the command project's index to serve a request.
use super::{internal_error, workspace, AlServer, Arc, Result, Url, Workspace};
use al_project::project::{
    load_app_manifest, package_folders_fingerprint, project_files_fingerprint, AlProject,
};
use al_symbols::SymbolIndex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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

enum Owner {
    Main,
    App(PathBuf),
}

impl AlServer {
    fn document_owner(
        &self,
        uri: &Url,
        primary: Option<&Path>,
        base: Option<&Path>,
    ) -> Option<Owner> {
        let main = &self.workspace;
        let folders = self.init_controls.source_folders.get();
        let Ok(path) = uri.to_file_path() else {
            return folders.is_none().then_some(Owner::Main);
        };
        let Some(root) = main.file_index.app_root_for(&path) else {
            // A loose file among several roots cannot inherit whichever app
            // happened to appear first in initialize.
            let single = folders.is_none()
                && (primary.is_none_or(|root| path.starts_with(root))
                    || al_workspace::is_virtual_package_file(&path));
            return single.then_some(Owner::Main);
        };
        let is_primary = primary == Some(root.as_path());
        if is_primary && folders.is_none() {
            return Some(Owner::Main);
        }
        // An open overlay alone is not permission to scan an arbitrary app.
        let in_scope = is_primary
            || if let Some(folders) = folders {
                folders.iter().any(|folder| path.starts_with(folder))
            } else {
                base.is_some_and(|base| path.starts_with(base) && root.starts_with(base))
            };
        if !in_scope {
            return primary.is_none().then_some(Owner::Main);
        }

        Some(Owner::App(root))
    }

    pub(super) async fn document_workspace(&self, uri: &Url) -> Result<Option<Arc<Workspace>>> {
        let main = &self.workspace;
        let primary = main.project.read().await.as_ref().map(|p| p.root.clone());
        let base = self
            .root_uri
            .read()
            .await
            .as_ref()
            .and_then(|uri| uri.to_file_path().ok());
        // A project view needs a trusted package owner. Open buffers can
        // still use the native queries and cached parses without either
        // the primary package index or unrelated workspace declarations.
        let local = || {
            main.documents.contains(uri).then(|| {
                let mut view = Workspace::new();
                view.documents = Arc::clone(&main.documents);
                view.builtins = Arc::clone(&main.builtins);
                Arc::new(view)
            })
        };
        let root = match self.document_owner(uri, primary.as_deref(), base.as_deref()) {
            Some(Owner::Main) => return Ok(Some(Arc::clone(main))),
            Some(Owner::App(root)) => root,
            None => return Ok(local()),
        };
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
        .map(|view| view.or_else(local))
        .map_err(|error| internal_error(format!("document package worker failed: {error}")))
    }
}

impl super::AlLsp {
    pub(crate) async fn reference_locations(
        &self,
        uri: Url,
        position: super::Position,
        include_declaration: bool,
    ) -> Result<Vec<super::Location>> {
        let server = Arc::clone(&self.0);
        self.offload_after_ready("references", super::ReadScope::Workspace, move || {
            // The standard reference walk is synchronous. Resolve lazily on its
            // blocking worker, once per app per pass, never once per identifier.
            let main = &server.workspace;
            let primary = main
                .project
                .blocking_read()
                .as_ref()
                .map(|p| p.root.clone());
            let base = server
                .root_uri
                .blocking_read()
                .as_ref()
                .and_then(|uri| uri.to_file_path().ok());
            let mut views = HashMap::new();
            let mut loose = None;
            let mut resolve = |file: &Url| {
                let view = match server.document_owner(file, primary.as_deref(), base.as_deref()) {
                    Some(Owner::Main) => return Arc::clone(main),
                    Some(Owner::App(root)) => views
                        .entry(root)
                        .or_insert_with_key(|root| {
                            let config = main.config.blocking_read().clone();
                            let mut projects = server.document_projects.blocking_lock();
                            let _build = server.init_controls.index_build.blocking_lock();
                            projects.resolve(main, &server.init_controls, root.clone(), config)
                        })
                        .clone(),
                    None => None,
                };
                // Loose files still participate in source navigation without
                // inheriting an unrelated app's dependency declarations.
                view.unwrap_or_else(|| {
                    Arc::clone(loose.get_or_insert_with(|| {
                        let mut source = Workspace::new();
                        source.documents = Arc::clone(&main.documents);
                        source.file_index = Arc::clone(&main.file_index);
                        Arc::new(source)
                    }))
                })
            };
            let source = resolve(&uri);
            al_analysis::queries::references::references_in_projects(
                &source,
                &uri,
                position.into(),
                include_declaration,
                resolve,
            )
            .map(|locations| locations.into_iter().map(Into::into).collect())
            .map_err(|error| error.to_string())
        })
        .await?
        .map_err(internal_error)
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
