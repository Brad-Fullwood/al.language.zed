//! A private, short-lived index for the offline journey. The ordinary package
//! visitor can skip missing sources and materialise navigation files. A journey
//! needs complete coverage and must never export a local cache path.
use super::{Files, IdentifierText, Path, PathBuf, Serialize, Url, Workspace};
use al_symbols::{app_reader, source_index, virtual_file, ObjectKind};
use std::collections::{BTreeMap, HashSet};

#[derive(Serialize)]
pub struct Dependency {
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub app_id: String,
    pub origin: &'static str,
}

pub(super) struct Scope {
    pub info: Dependency,
    archive: PathBuf,
    defines: std::sync::Arc<[String]>,
    pending: BTreeMap<String, String>,
    tables: Vec<(String, String)>,
}

impl Scope {
    pub fn load(file: &Path, name: &str) -> Result<Self, String> {
        if name.trim().is_empty() {
            return Err("--include-package requires a package name".into());
        }
        let root = file
            .ancestors()
            .skip(1)
            .find(|dir| dir.join("app.json").is_file())
            .ok_or("--include-package requires an enclosing app.json")?;
        let config =
            al_project::config::AlConfig::load_effective(root).map_err(|e| e.to_string())?;
        let manifest = al_project::project::load_app_manifest(root).map_err(|e| e.to_string())?;
        let packages = al_project::project::configured_symbol_package_candidates(
            root,
            &config,
            &manifest.dependencies,
        )
        .map_err(|e| e.to_string())?;
        let mut selected = None;
        // Resolve identity before loading symbols: loading can coalesce versions.
        for path in packages {
            let manifest = app_reader::read_app_manifest_file(&path).map_err(|e| e.to_string())?;
            if manifest.name.is_identifier(name) && selected.replace(path).is_some() {
                return Err(format!(
                    "Multiple dependency packages named '{name}'. Keep one version."
                ));
            }
        }
        let archive = selected.ok_or_else(|| format!("No dependency package named '{name}'"))?;
        let package = app_reader::read_app_file(&archive).map_err(|e| e.to_string())?;
        if !package.name.is_identifier(name)
            || manifest
                .dependencies
                .iter()
                .any(|dep| dep.name.is_identifier(name) && !package.satisfies_dependency(dep))
        {
            return Err(format!(
                "Dependency '{name}' does not match the project identity or minimum version"
            ));
        }
        let index = source_index::get_or_build(&archive).map_err(|e| e.to_string())?;
        let incomplete = || {
            format!("Dependency '{name}' requires complete embedded AL source. Generated outlines and partial packages are unsupported.")
        };
        let mut paths = HashSet::new();
        let mut tables = Vec::new();
        for entry in package.objects.iter().filter(|entry| !entry.synthetic) {
            let path = index.source_path_for_entry(entry).ok_or_else(incomplete)?;
            paths.insert(path);
            if entry.kind == ObjectKind::Table {
                tables.push((entry.name.clone(), path.to_owned()));
            }
        }
        let pending = index.extract_all_sources().map_err(|e| e.to_string())?;
        if paths.is_empty()
            || pending.len() != paths.len()
            || pending.iter().any(|(path, text)| {
                !paths.contains(path.as_str())
                    || al_emit::package::checked_entry_name(path).is_err()
                    || virtual_file::is_generated_outline(text.trim_start_matches('\u{feff}'))
            })
        {
            return Err(incomplete());
        }
        Ok(Self {
            info: Dependency {
                name: package.name,
                publisher: package.publisher,
                version: package.version,
                app_id: package.app_id,
                origin: "embeddedSource",
            },
            archive,
            defines: index.preprocessor_symbols(),
            pending: pending.into_iter().collect(),
            tables,
        })
    }

    pub fn candidates(
        &mut self,
        ws: &Workspace,
        files: &mut Files,
        names: &[&str],
    ) -> Result<(), String> {
        let filter = crate::queries::identifier_set_prefilter(ws, names);
        let paths: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, text)| {
                filter.as_ref().map_or_else(
                    || {
                        names
                            .iter()
                            .any(|name| al_syntax::contains_identifier(text, name))
                    },
                    |f| f.is_match(text.as_bytes()),
                )
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in paths {
            self.add(ws, files, &path)?;
        }
        Ok(())
    }

    // An extension can own the selected field even when its base source
    // never mentions it. Only fetch that base, not every package table.
    pub fn bases(&mut self, ws: &Workspace, files: &mut Files) -> Result<(), String> {
        for (table, path) in std::mem::take(&mut self.tables) {
            if !ws
                .file_index
                .extensions_of(&table, "tableextension")
                .is_empty()
                || !ws.file_index.object_paths(&table).is_empty()
            {
                self.add(ws, files, &path)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, ws: &Workspace, files: &mut Files, source: &str) -> Result<(), String> {
        let Some(text) = self.pending.remove(source) else {
            return Ok(());
        };
        // A child of a regular file cannot alias an actual workspace file.
        // This is an in-memory binding key only. Report the archive member.
        let path = self.archive.join(source);
        let uri = Url::from_file_path(&path).map_err(|_| "Invalid package path")?;
        let text = text.trim_start_matches('\u{feff}');
        let tree = al_syntax::AlParser::parse_quick_with_symbols(text, &self.defines).tree;
        if tree.root_node().has_error() {
            return Err(format!("Incomplete dependency source in {source}"));
        }
        ws.documents
            .open(uri.clone(), text.to_owned())
            .map_err(|e| e.to_string())?;
        ws.documents
            .set_preprocessor_symbols(&uri, self.defines.clone());
        ws.file_index.add_file_with_tree(
            uri.to_file_path().map_err(|_| "Invalid package path")?,
            text.to_owned(),
            tree,
        );
        files.insert(
            uri,
            (PathBuf::from("package").join(source), PathBuf::from(source)),
        );
        Ok(())
    }
}
