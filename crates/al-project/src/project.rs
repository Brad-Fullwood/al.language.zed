//! AL project discovery.
//!
//! Finds `app.json` manifests, locates `.alpackages`, and provides NuGet feed URLs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::DiscoveryError;
use al_types::app_json::AppJson;
use al_types::regular_file::{open_regular_file, read_text_up_to, MAX_APP_JSON_BYTES};

#[derive(Debug, Clone)]
pub struct AlProject {
    pub root: PathBuf,
    pub app_json: AppManifest,
    pub packages_dir: PathBuf,
    pub packages: Vec<PathBuf>,
    /// Server configs from launch.json for downloading symbols from a BC instance.
    pub server_configs: Vec<al_bc::launch::BcServerConfig>,
    /// Why `server_configs` is empty when a debug configuration file exists but
    /// could not be read.
    ///
    /// A `launch.json` typo used to abort project discovery, so one bad
    /// `environmentType` took down the symbol index and every symbol query with
    /// it. Nothing outside the BC connection paths needs that file, so the
    /// problem is recorded and the project loads.
    pub launch_config_error: Option<String>,
}

/// Fully resolved package-cache directory and deterministic `.app` selection
/// for one project's effective settings.
///
/// Package discovery does not require a valid `app.json`. Native verification
/// uses this before manifest validation so malformed manifests can still be
/// reported as structured compiler diagnostics instead of being short-circuited
/// by workspace discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolPackageSelection {
    pub packages_dir: PathBuf,
    pub packages: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppManifest {
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    #[serde(default)]
    pub dependencies: Vec<AppDependency>,
    #[serde(default)]
    pub application: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
}

pub use al_types::regular_file::read_regular_text_file;
pub(crate) use al_types::regular_file::strip_utf8_bom;
/// A dependency entry in app.json.
///
/// Canonical type from crate::symbols — unified so no field-for-field conversion is needed.
pub use al_types::AppDependency;

#[derive(Debug, Clone)]
pub struct NuGetFeed {
    pub name: String,
    pub index_url: String,
    /// The feed holds Microsoft's apps with their AL source, under package IDs
    /// without `.symbols`.
    pub microsoft_source: bool,
}

// Well-known BC package GUIDs for implicit dependencies.
const APPLICATION_APP_ID: &str = "c1335042-3002-4257-bf8a-75c898ccb1b8";
const BASE_APPLICATION_APP_ID: &str = "437dbf0e-84ff-417a-965d-ed2bb9650972";
const BUSINESS_FOUNDATION_APP_ID: &str = "f3552374-a1f2-4356-848e-196002525837";
const SYSTEM_APPLICATION_APP_ID: &str = "63ca2fa4-4f03-4f2b-a480-172fef340d3f";
const SYSTEM_APP_ID: &str = "8874ed3a-0643-4247-9ced-7a7002f7135d";

/// Derive the implicit System package's minimum version from project-owned
/// manifest data. `application` is the normal source because projects often
/// keep `platform = "1.0.0.0"` while targeting a current application release;
/// a platform-only/System-only project falls back to its own `platform`.
///
/// Never substitute a hard-coded "current BC" release here. That silently
/// changes the dependency graph as time passes and made older platform-only
/// projects request unrelated symbol packages.
fn implicit_system_version(manifest: &AppManifest) -> Option<String> {
    for version in [
        manifest.application.as_deref(),
        manifest.platform.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let major = version.split('.').next().unwrap_or_default();
        if !major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(format!("{major}.0.0.0"));
        }
    }

    // Preserve malformed project input for the downstream validator/error
    // rather than inventing a dependency version unrelated to the manifest.
    manifest
        .platform
        .as_ref()
        .filter(|version| !version.trim().is_empty())
        .cloned()
}

impl AlProject {
    /// Compute the full dependency list including implicit BC dependencies.
    pub fn all_dependencies(&self) -> Vec<AppDependency> {
        let mut deps = self.app_json.dependencies.clone();

        if let Some(app_version) = &self.app_json.application {
            for (id, name) in [
                (APPLICATION_APP_ID, "Application"),
                (BASE_APPLICATION_APP_ID, "Base Application"),
                (BUSINESS_FOUNDATION_APP_ID, "Business Foundation"),
                (SYSTEM_APPLICATION_APP_ID, "System Application"),
            ] {
                if !deps.iter().any(|d| d.id.eq_ignore_ascii_case(id)) {
                    deps.push(AppDependency {
                        id: id.to_string(),
                        name: name.to_string(),
                        publisher: "Microsoft".to_string(),
                        version: app_version.clone(),
                    });
                }
            }
        }

        if self.app_json.platform.is_some()
            && !deps
                .iter()
                .any(|d| d.id.eq_ignore_ascii_case(SYSTEM_APP_ID))
        {
            if let Some(platform_version) = implicit_system_version(&self.app_json) {
                deps.push(AppDependency {
                    id: SYSTEM_APP_ID.to_string(),
                    name: "System".to_string(),
                    publisher: "Microsoft".to_string(),
                    version: platform_version,
                });
            }
        }

        deps
    }

    /// Apply the symbol-package paths from the merged workspace configuration.
    ///
    /// Relative paths are resolved from the directory containing `app.json`,
    /// matching how AL project settings are normally interpreted. The package
    /// cache is searched first, followed by `appLocalFolderPaths`; when the same
    /// package version appears in more than one folder, the earlier folder wins.
    pub fn apply_symbol_settings(
        &mut self,
        config: &crate::config::AlConfig,
    ) -> Result<(), DiscoveryError> {
        let selection = select_symbol_packages(
            &self.root,
            config,
            &self.app_json.dependencies,
            VersionSelection::Newest,
        )?;
        self.packages_dir = selection.packages_dir;
        self.packages = selection.packages;
        Ok(())
    }

    /// Resolve the editor selection and diagnostic inventory in one folder scan.
    pub fn apply_symbol_settings_with_inventory(
        &mut self,
        config: &crate::config::AlConfig,
    ) -> Result<PackageInventory, DiscoveryError> {
        let mut inventory = PackageInventory::default();
        let selection = select_symbol_packages(
            &self.root,
            config,
            &self.app_json.dependencies,
            VersionSelection::Inventory(&mut inventory),
        )?;
        self.packages_dir = selection.packages_dir;
        self.packages = selection.packages;
        let mut seen = std::collections::HashSet::new();
        inventory.paths.extend(self.packages.iter().cloned());
        inventory.paths.retain(|path| seen.insert(path.clone()));
        Ok(inventory)
    }
}

fn resolve_project_path(project_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    }
}

/// Resolve and scan every symbol-package folder configured for a project.
///
/// The primary cache wins ties for a package identity and version, followed by
/// `appLocalFolderPaths` in settings order. The scan itself is strict:
/// unreadable paths and non-directories are returned as errors, while missing
/// optional folders are treated as empty.
pub fn configured_symbol_packages(
    project_root: &Path,
    config: &crate::config::AlConfig,
) -> Result<SymbolPackageSelection, DiscoveryError> {
    // Native verification still needs a package inventory for invalid app.json.
    let manifest = load_app_manifest(project_root).ok();
    select_symbol_packages(
        project_root,
        config,
        manifest
            .as_ref()
            .map_or(&[], |app| app.dependencies.as_slice()),
        VersionSelection::Newest,
    )
}

/// Field Journey must reject multiple matching archives before the symbol
/// index coalesces versions. Apply the same trust and dependency constraints
/// as editor discovery, including the project's minimum versions.
pub fn configured_symbol_package_candidates(
    project_root: &Path,
    config: &crate::config::AlConfig,
    dependencies: &[AppDependency],
) -> Result<Vec<PathBuf>, DiscoveryError> {
    Ok(select_symbol_packages(
        project_root,
        config,
        dependencies,
        VersionSelection::AllEligible,
    )?
    .packages)
}

/// Diagnostic candidates in folder priority order. Only direct dependencies
/// need their superseded versions retained for Doctor and event analysis.
#[derive(Default)]
pub struct PackageInventory {
    pub paths: Vec<PathBuf>,
    pub incompatible: std::collections::HashSet<PathBuf>,
}

enum VersionSelection<'a> {
    Inventory(&'a mut PackageInventory),
    Newest,
    AllEligible,
}

fn select_symbol_packages(
    project_root: &Path,
    config: &crate::config::AlConfig,
    dependencies: &[AppDependency],
    versions: VersionSelection<'_>,
) -> Result<SymbolPackageSelection, DiscoveryError> {
    let (packages_dir, mut folders) = symbol_package_folders(project_root, config);
    // A folder written inside the project that a repository link carries
    // outside it is read only once the project is trusted.
    folders.retain(|folder| {
        let escapes = crate::trust::escapes_untrusted_project(project_root, folder);
        if escapes {
            tracing::warn!(
                path = %folder.display(),
                "a symbol folder resolves outside the project and the project is not trusted, \
                 so its packages are not read"
            );
        }
        !escapes
    });
    let packages = scan_package_folders(&folders, dependencies, versions)?;
    Ok(SymbolPackageSelection {
        packages_dir,
        packages,
    })
}

/// The package cache folder, and every folder `config` names for the
/// project at `project_root` in the order they are searched, the package
/// cache first.
fn symbol_package_folders(
    project_root: &Path,
    config: &crate::config::AlConfig,
) -> (PathBuf, Vec<PathBuf>) {
    let packages_dir = config
        .package_cache_path
        .as_deref()
        .map(|path| resolve_project_path(project_root, path))
        .unwrap_or_else(|| project_root.join(".alpackages"));
    let mut folders = Vec::with_capacity(1 + config.app_local_folder_paths.len());
    folders.push(packages_dir.clone());
    folders.extend(
        config
            .app_local_folder_paths
            .iter()
            .map(|path| resolve_project_path(project_root, path)),
    );
    (packages_dir, folders)
}

/// A stamp of the symbol package folders `config` names for the project at
/// `project_root`: each folder's path, whether it is read, and the name,
/// size and mtime of each `.app` file in it. A process that keeps packages
/// loaded compares it to know when to read the folders again.
///
/// One directory listing per folder and one `stat` per `.app` file, so it
/// can run before every request. The listing shows every file added, removed
/// or renamed, so the folder's own mtime is left out: it also moves for the
/// temporary files a download writes beside a package. A package rewritten
/// in place keeps its name and changes its mtime.
pub fn package_folders_fingerprint(project_root: &Path, config: &crate::config::AlConfig) -> u64 {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    let (_, folders) = symbol_package_folders(project_root, config);
    for folder in &folders {
        let path = folder.as_os_str().as_encoded_bytes();
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path);
        // Trust decides whether a linked folder is read, so a grant or a
        // revoke changes the packages as a new file does.
        hasher.update([u8::from(crate::trust::escapes_untrusted_project(
            project_root,
            folder,
        ))]);
        let Ok(entries) = std::fs::read_dir(folder) else {
            hasher.update([0u8]);
            continue;
        };
        let mut packages: Vec<(std::ffi::OsString, Option<(u64, u128)>)> = entries
            .flatten()
            .filter(|entry| {
                Path::new(&entry.file_name())
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
            })
            .map(|entry| {
                // Follows a link, as the scan does, so a link pointed at
                // another package moves the stamp.
                let stamp = std::fs::metadata(entry.path()).ok().map(|metadata| {
                    let modified = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|since| since.as_nanos())
                        .unwrap_or_default();
                    (metadata.len(), modified)
                });
                (entry.file_name(), stamp)
            })
            .collect();
        packages.sort();
        hasher.update([1u8]);
        hasher.update((packages.len() as u64).to_le_bytes());
        for (name, stamp) in &packages {
            let name = name.as_encoded_bytes();
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name);
            match stamp {
                Some((length, modified)) => {
                    hasher.update([1u8]);
                    hasher.update(length.to_le_bytes());
                    hasher.update(modified.to_le_bytes());
                }
                None => hasher.update([0u8]),
            }
        }
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"))
}

pub fn find_project(start: &Path) -> Result<AlProject, DiscoveryError> {
    let start = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir()?.join(start)
    };

    let mut searched = Vec::new();
    // A malformed `app.json` in the *start* directory is the user's own
    // project and stays a hard error. A malformed manifest elsewhere *inside*
    // the start directory's subtree (a broken child project) must not hide a
    // perfectly valid project found later in the walk, so it is recorded and
    // only reported if nothing valid turns up.
    //
    // Manifests **above** the start directory are a different matter: an
    // unrelated stray `$HOME/app.json` has nothing to do with this workspace.
    // Deferring its error made discovery answer `InvalidAppJson` where the
    // truthful answer is `NoProjectFound` — and the workspace's syntax-only
    // fallback only special-cases `NoProjectFound`, so a junk file in a parent
    // directory could break opening any non-AL folder. Ancestor failures stay
    // warn-only.
    let mut deferred_error: Option<DiscoveryError> = None;
    let try_dir = |dir: &Path,
                   deferred_error: &mut Option<DiscoveryError>|
     -> Result<Option<AlProject>, DiscoveryError> {
        match try_load_project(dir) {
            Ok(project) => Ok(project),
            Err(error) if dir == start => Err(error),
            Err(error) => {
                tracing::warn!(
                    path = %dir.display(),
                    %error,
                    "skipping directory with unloadable app.json during project discovery"
                );
                if dir.starts_with(&start) {
                    deferred_error.get_or_insert(error);
                }
                Ok(None)
            }
        }
    };

    let mut current = Some(start.as_path());
    while let Some(dir) = current {
        searched.push(dir.to_path_buf());
        if let Some(project) = try_dir(dir, &mut deferred_error)? {
            return Ok(project);
        }
        current = dir.parent();
    }

    let entries =
        std::fs::read_dir(&start).map_err(|source| DiscoveryError::WorkspaceDirectory {
            path: start.clone(),
            source,
        })?;
    for entry in entries {
        let entry = entry.map_err(|source| DiscoveryError::WorkspaceDirectory {
            path: start.clone(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|source| DiscoveryError::WorkspaceDirectory {
                path: path.clone(),
                source,
            })?;
        if file_type.is_dir() {
            let dir_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if dir_name.starts_with('.') || dir_name.eq_ignore_ascii_case("node_modules") {
                continue;
            }
            searched.push(path.clone());
            if let Some(project) = try_dir(&path, &mut deferred_error)? {
                return Ok(project);
            }
        }
    }

    // Nothing valid anywhere: a recorded manifest error explains the failure
    // better than a bare "no project found".
    if let Some(error) = deferred_error {
        return Err(error);
    }

    let searched_str = searched
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");

    Err(DiscoveryError::NoProjectFound {
        start: start.to_path_buf(),
        searched: searched_str,
    })
}

/// Load the exact `app.json` in `project_root` with the same size and schema
/// validation used by workspace discovery.
///
/// A path that is not a regular file is refused, so a link the repository
/// ships to a device or a FIFO neither stalls the load nor feeds it an endless
/// stream. A link to a regular file loads.
pub fn load_app_manifest(project_root: &Path) -> Result<AppManifest, DiscoveryError> {
    load_app_manifest_capped(project_root, MAX_APP_JSON_BYTES)
}

/// [`load_app_manifest`] with the size cap passed in, so a test can use a
/// small one.
fn load_app_manifest_capped(project_root: &Path, cap: u64) -> Result<AppManifest, DiscoveryError> {
    let app_json_path = project_root.join("app.json");
    let invalid = |error: String| DiscoveryError::InvalidAppJson {
        path: app_json_path.clone(),
        error,
    };
    let too_large = |what: String| {
        invalid(format!(
            "app.json {what}, refusing to parse (cap = {cap} bytes)"
        ))
    };

    let metadata = std::fs::metadata(&app_json_path)
        .map_err(|error| invalid(format!("cannot inspect file: {error}")))?;
    if !metadata.is_file() {
        return Err(invalid("path is not a regular file".to_string()));
    }
    if metadata.len() > cap {
        return Err(too_large(format!("is {} bytes", metadata.len())));
    }

    let file = open_regular_file(&app_json_path)
        .ok_or_else(|| invalid("cannot open file as a regular file".to_string()))?;
    let content = read_text_up_to(file, cap)
        .map_err(|error| invalid(format!("cannot read file: {error}")))?
        .ok_or_else(|| too_large("holds more bytes than the cap".to_string()))?;
    // Keep typed deserialization so duplicate identity fields still fail discovery.
    let (content, _) = al_types::jsonc::normalize_manifest(&content);
    serde_json::from_str(&content).map_err(|error| invalid(error.to_string()))
}

/// The object ID ranges `app.json` in `project_root` declares, from `idRanges`
/// and the single `idRange`, as inclusive `(from, to)` pairs.
///
/// `None` when `app.json` cannot be read as JSON under the size and regular
/// file rules of [`AppJson::load`]. A range with a wrong bound is left out.
pub fn load_id_ranges(project_root: &Path) -> Option<Vec<(i64, i64)>> {
    let (app, _) = AppJson::load(project_root).ok()?;
    Some(app.id_ranges)
}

/// Read the debug configuration of the project at `project_root` into the
/// pair [`AlProject::server_configs`] and [`AlProject::launch_config_error`]
/// hold: its AL server configurations, or none and the reason the file could
/// not be read.
pub fn load_launch_configs(
    project_root: &Path,
) -> (Vec<al_bc::launch::BcServerConfig>, Option<String>) {
    match al_bc::launch::find_launch_config(project_root) {
        Ok(found) => (found.map(|file| file.configs).unwrap_or_default(), None),
        Err(error) => {
            tracing::warn!(%error, "AL project loaded without its debug configuration");
            (Vec::new(), Some(error.to_string()))
        }
    }
}

/// A hash of the files an [`AlProject`] keeps in memory besides its packages:
/// `app.json`, `.zed/debug.json` and `.vscode/launch.json` under
/// `project_root`. A process that keeps one project loaded compares it to
/// know when to read them again.
///
/// Hashed by content, up to the 1 MiB both loaders accept. An edit such as
/// `25.0.0.0` to `26.0.0.0` keeps the file's length, and inside one tick of the
/// filesystem clock it keeps the mtime too. A path that is not a regular file,
/// such as a link to a FIFO, is hashed as an absent file and never waited on.
pub fn project_files_fingerprint(project_root: &Path) -> u64 {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut hasher = Sha256::new();
    hasher.update(project_root.as_os_str().as_encoded_bytes());
    let [zed_debug, vscode_launch] = al_bc::launch::launch_file_paths(project_root);
    for path in [project_root.join("app.json"), zed_debug, vscode_launch] {
        let mut content = Vec::new();
        let read = open_regular_file(&path)
            .map(|file| file.take(MAX_APP_JSON_BYTES + 1).read_to_end(&mut content));
        match read {
            Some(Ok(length)) => {
                hasher.update([1u8]);
                hasher.update((length as u64).to_le_bytes());
                hasher.update(&content);
            }
            _ => hasher.update([0u8]),
        }
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"))
}

fn try_load_project(dir: &Path) -> Result<Option<AlProject>, DiscoveryError> {
    let app_json_path = dir.join("app.json");
    // is_file() treats a dangling link or directory as a missing manifest.
    // Only skip absent entries. Let the manifest reader diagnose the rest.
    if matches!(app_json_path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }

    let manifest = load_app_manifest(dir)?;

    let packages_dir = dir.join(".alpackages");
    let packages = if crate::trust::escapes_untrusted_project(dir, &packages_dir) {
        tracing::warn!(
            path = %packages_dir.display(),
            "the project's .alpackages resolves outside it and the project is not trusted, so its \
             packages are not read"
        );
        Vec::new()
    } else {
        scan_package_folders(
            std::slice::from_ref(&packages_dir),
            &manifest.dependencies,
            VersionSelection::Newest,
        )?
    };
    let (server_configs, launch_config_error) = load_launch_configs(dir);

    Ok(Some(AlProject {
        root: dir.to_path_buf(),
        app_json: manifest,
        packages_dir,
        packages,
        server_configs,
        launch_config_error,
    }))
}

fn package_guid(id: &str) -> Option<String> {
    al_types::app_json::normalized_guid(id)
        .filter(|id| id != "00000000-0000-0000-0000-000000000000")
}

/// A direct dependency can be renamed. Its GUID wins over a display-name
/// collision with another dependency. Unrelated and implicit apps have no
/// direct constraint, so this is deliberately not an allowlist.
fn matches_direct_dependencies(
    id: &str,
    app: &al_symbols::manifest::NavxManifest,
    direct: &[(String, &AppDependency)],
) -> bool {
    if let Some((_, dep)) = direct.iter().find(|(key, _)| key == id) {
        return dep.version.is_empty()
            || app.version.is_empty()
            || al_symbols::model::version_at_least(&app.version, &dep.version);
    }
    !direct.iter().any(|(_, dep)| {
        !dep.name.is_empty()
            && !dep.publisher.is_empty()
            && app.name.eq_ignore_ascii_case(&dep.name)
            && app.publisher.eq_ignore_ascii_case(&dep.publisher)
    })
}

/// Scan in folder priority order. Resolve identities before discarding any
/// duplicate filenames: a higher priority folder can contain an incompatible app.
fn scan_package_folders(
    folders: &[PathBuf],
    dependencies: &[AppDependency],
    mut versions: VersionSelection<'_>,
) -> Result<Vec<PathBuf>, DiscoveryError> {
    use al_symbols::model::version_at_least;

    let direct: Vec<_> = dependencies
        .iter()
        .filter_map(|dep| package_guid(&dep.id).map(|id| (id, dep)))
        .collect();
    let mut selected = std::collections::HashMap::<String, (String, PathBuf)>::new();
    let mut packages = Vec::new();
    let mut seen_filenames = std::collections::HashSet::new();

    for folder in folders {
        match std::fs::metadata(folder) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(DiscoveryError::PackageFolder {
                    path: folder.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "configured symbol package path is not a directory",
                    ),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(path = %folder.display(), "symbol package folder does not exist; skipping");
                continue;
            }
            Err(source) => {
                return Err(DiscoveryError::PackageFolder {
                    path: folder.clone(),
                    source,
                });
            }
        }

        let entries =
            std::fs::read_dir(folder).map_err(|source| DiscoveryError::PackageFolder {
                path: folder.clone(),
                source,
            })?;
        let mut folder_packages = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| DiscoveryError::PackageFolder {
                path: folder.clone(),
                source,
            })?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|source| DiscoveryError::PackageFolder {
                    path: path.clone(),
                    source,
                })?;
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            {
                continue;
            }
            if file_type.is_file() {
                folder_packages.push(path);
            } else if file_type.is_symlink() {
                // Resolve the target: a dangling symlink or one pointing at a
                // directory is not a loadable package, and admitting it would
                // fail the whole atomic batch load later. Skip it with a
                // warning instead.
                match std::fs::metadata(&path) {
                    Ok(target) if target.is_file() => folder_packages.push(path),
                    Ok(_) => {
                        tracing::warn!(
                            path = %path.display(),
                            "ignoring .app symlink that resolves to a non-file"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "ignoring dangling .app symlink"
                        );
                    }
                }
            }
        }
        folder_packages.sort();

        for path in folder_packages {
            // The symbol loader already reads NAVX metadata, but its per-ID
            // deduplication runs after discovery and cannot recover a discarded path.
            let identified = al_symbols::app_reader::read_app_manifest_file(&path)
                .ok()
                .and_then(|app| package_guid(&app.app_id).map(|id| (id, app)));
            if let Some((id, app)) = identified {
                let eligible = matches_direct_dependencies(&id, &app, &direct);
                if let VersionSelection::Inventory(inventory) = &mut versions {
                    if direct.iter().any(|(key, _)| key == &id) {
                        inventory.paths.push(path.clone());
                        if !eligible {
                            inventory.incompatible.insert(path.clone());
                        }
                    }
                }
                if !eligible {
                    continue;
                }
                if matches!(versions, VersionSelection::AllEligible) {
                    packages.push(path);
                    continue;
                }
                if let Some((version, _)) = selected.get(&id) {
                    // Keep folder priority on ties and incomparable versions, as in SymbolIndex.
                    if !version_at_least(&app.version, version)
                        || version_at_least(version, &app.version)
                    {
                        continue;
                    }
                }
                selected.insert(id, (app.version, path));
                continue;
            }
            // Preserve filename precedence and loader diagnostics for legacy
            // packages without usable identity metadata and unreadable archives.
            let filename = path
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if seen_filenames.insert(filename) {
                packages.push(path);
            }
        }
    }

    if matches!(versions, VersionSelection::AllEligible) {
        // The same folder can be configured as both cache and local folder.
        packages.sort();
        packages.dedup();
        return Ok(packages);
    }
    let mut packages = dedup_package_versions(packages);
    packages.extend(selected.into_values().map(|(_, path)| path));
    packages.sort();
    Ok(packages)
}

/// Keep only the highest version when `.alpackages` holds several versions
/// of the same package (`Publisher_Name_1.0.0.0.app` + `_1.0.2.0.app`).
///
/// Real project folders accumulate old versions (every symbol download or
/// vendor update adds one); loading all of them indexed every object once
/// PER VERSION — duplicate search results, doubled symbol counts, and
/// ambiguous go-to-definition. Files whose names don't end in a parseable
/// dotted version are kept unconditionally (e.g. `System.app`).
fn dedup_package_versions(packages: Vec<PathBuf>) -> Vec<PathBuf> {
    fn split_versioned(path: &Path) -> Option<(String, Vec<u64>)> {
        let stem = path.file_stem()?.to_str()?;
        let (prefix, version) = stem.rsplit_once('_')?;
        let parts: Vec<u64> = version
            .split('.')
            .map(|p| p.parse::<u64>())
            .collect::<std::result::Result<_, _>>()
            .ok()?;
        if parts.is_empty() {
            return None;
        }
        Some((prefix.to_lowercase(), parts))
    }

    let mut best: std::collections::HashMap<String, (Vec<u64>, PathBuf)> =
        std::collections::HashMap::new();
    let mut unversioned: Vec<PathBuf> = Vec::new();

    for path in packages {
        match split_versioned(&path) {
            Some((key, version)) => match best.get(&key) {
                Some((existing, _)) if *existing >= version => {}
                _ => {
                    best.insert(key, (version, path));
                }
            },
            None => unversioned.push(path),
        }
    }

    let mut result: Vec<PathBuf> = best
        .into_values()
        .map(|(_, p)| p)
        .chain(unversioned)
        .collect();
    result.sort();
    result
}

/// Built-in NuGet feeds, tried in order until one serves the package.
///
/// `MSAppsV2` (versions 26 on) and `MSApps` (17 on) come first, as they hold
/// Microsoft's apps with their AL source. A package from a symbols feed has
/// declarations only, so go to definition stops at a signature and local event
/// subscribers are missing. Other publishers are not on the source feeds and
/// are not asked for there.
///
/// Microsoft's own client lists `MSSymbolsV2` for Microsoft apps and
/// `AppSourceSymbols` for every other publisher
/// (`NuGetPackageDownloader.cs:47,49,815-826`). `MSSymbols` (V1) stays last because
/// it holds older builds that V2 no longer lists (998 versions of BaseApplication
/// against 434 on V2, audit 2026-10-26).
pub fn nuget_feeds() -> Vec<NuGetFeed> {
    let feed = |name: &str, id: &str, microsoft_source: bool| {
        NuGetFeed {
        name: name.into(),
        index_url: format!(
            "https://pkgs.dev.azure.com/dynamicssmb2/DynamicsBCPublicFeeds/_packaging/{id}/nuget/v3/index.json"
        ),
        microsoft_source,
    }
    };
    vec![
        feed("MS Apps V2", "MSAppsV2", true),
        feed("MS Apps", "MSApps", true),
        feed("BC Symbols V2", "MSSymbolsV2", false),
        feed("AppSource Symbols", "AppSourceSymbols", false),
        feed("BC Symbols", "MSSymbols", false),
    ]
}

/// The per-user data directory al-lsp keeps its state under:
/// `$XDG_DATA_HOME`, else `$HOME/.local/share`, else on Windows
/// `%LOCALAPPDATA%`. Windows sets neither XDG variable nor `HOME`, so the test
/// results store failed there with "neither XDG_DATA_HOME nor HOME is set".
pub fn user_data_dir() -> Option<PathBuf> {
    let non_empty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    non_empty("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".local").join("share")))
        .or_else(|| {
            if cfg!(target_os = "windows") {
                non_empty("LOCALAPPDATA").map(PathBuf::from)
            } else {
                None
            }
        })
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from).or({
        #[cfg(target_os = "windows")]
        {
            std::env::var("USERPROFILE").ok().map(PathBuf::from)
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    })
}

#[cfg(test)]
mod dedup_tests {
    use super::dedup_package_versions;
    use std::path::PathBuf;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn keeps_only_highest_version_per_package() {
        let result = dedup_package_versions(paths(&[
            "/p/Microsoft_Application_27.3.44313.45677.app",
            "/p/Microsoft_Application_27.4.45366.45675.app",
            "/p/Insight Works_Product Configurator_4.0.9405.1.app",
            "/p/Insight Works_Product Configurator_4.0.9447.1.app",
        ]));
        let names: Vec<String> = result
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "Insight Works_Product Configurator_4.0.9447.1.app",
                "Microsoft_Application_27.4.45366.45675.app",
            ],
            "only the newest version of each package may remain"
        );
    }

    /// Files without a parseable version suffix are kept unconditionally,
    /// and different packages never collapse into each other.
    #[test]
    fn unversioned_and_distinct_packages_survive() {
        let result = dedup_package_versions(paths(&[
            "/p/System.app",
            "/p/Microsoft_Application_27.4.45366.45675.app",
            "/p/Microsoft_Base Application_27.4.45366.45675.app",
        ]));
        assert_eq!(result.len(), 3, "got: {result:?}");
    }

    /// Version comparison is numeric, not lexicographic: 10.0 > 9.0.
    #[test]
    fn version_compare_is_numeric() {
        let result = dedup_package_versions(paths(&[
            "/p/Vendor_App_9.0.0.0.app",
            "/p/Vendor_App_10.0.0.0.app",
        ]));
        assert_eq!(
            result[0].file_name().unwrap().to_string_lossy(),
            "Vendor_App_10.0.0.0.app"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AlConfig;
    use std::path::PathBuf;

    #[test]
    fn test_find_project_with_temp_dir() {
        let tmp = tempdir();
        let project_dir = tmp.join("my-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": "Test", "publisher": "Test", "version": "1.0.0.0"
            })
            .to_string(),
        )
        .unwrap();

        let project = find_project(&project_dir).unwrap();
        assert_eq!(project.root, project_dir);
        assert_eq!(project.app_json.name, "Test");
    }

    /// A clone that commits `.alpackages` as a link to a directory outside it
    /// would have that directory's packages indexed and served to an agent.
    /// Containment already stopped trusting such a root for path parameters.
    #[cfg(unix)]
    #[test]
    fn a_linked_alpackages_is_not_read_for_an_untrusted_project() {
        let tmp = tempdir();
        let project_dir = tmp.join("project");
        let outside = tmp.join("outside");
        write_valid_manifest(&project_dir, "Test");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("Other_Private_1.0.0.0.app"), b"package").unwrap();
        std::os::unix::fs::symlink(&outside, project_dir.join(".alpackages")).unwrap();

        let project = find_project(&project_dir).unwrap();
        assert!(project.packages.is_empty(), "{:?}", project.packages);
        let selection = configured_symbol_packages(&project_dir, &AlConfig::default()).unwrap();
        assert!(selection.packages.is_empty(), "{:?}", selection.packages);
    }

    fn write_valid_manifest(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": name, "publisher": "Test", "version": "1.0.0.0"
            })
            .to_string(),
        )
        .unwrap();
    }

    /// A malformed `app.json` in an *ancestor* directory (e.g. junk in
    /// `$HOME`) must not abort discovery before the child scan finds the
    /// user's valid project one level below the start.
    #[test]
    fn find_project_survives_malformed_ancestor_app_json() {
        let tmp = tempdir();
        std::fs::write(tmp.join("app.json"), "{ not json").unwrap();
        let start = tmp.join("workspace");
        std::fs::create_dir_all(&start).unwrap();
        let child = start.join("my-project");
        write_valid_manifest(&child, "Child Project");

        let project = find_project(&start).expect("valid child project must be discovered");
        assert_eq!(project.app_json.name, "Child Project");
        assert_eq!(project.root, child);
    }

    /// A malformed sibling subdirectory must not stop the scan from reaching
    /// a valid subdirectory project.
    #[test]
    fn find_project_skips_malformed_sibling_subdirectory() {
        let tmp = tempdir();
        let start = tmp.join("workspace");
        let broken = start.join("a-broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("app.json"), "{ definitely not json").unwrap();
        let valid = start.join("b-valid");
        write_valid_manifest(&valid, "Valid Project");

        let project = find_project(&start).expect("valid sibling project must be discovered");
        assert_eq!(project.app_json.name, "Valid Project");
    }

    #[cfg(unix)]
    #[test]
    fn find_project_reports_dangling_root_manifest_before_valid_child() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("app.json");
        std::os::unix::fs::symlink("missing.json", &manifest).unwrap();
        write_valid_manifest(&tmp.path().join("child"), "Child");

        assert!(matches!(
            find_project(tmp.path()),
            Err(DiscoveryError::InvalidAppJson { path, .. }) if path == manifest
        ));
    }

    #[cfg(unix)]
    #[test]
    fn find_project_reports_a_stale_manifest_link_unless_a_valid_sibling_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let start = tmp.path();
        let broken = start.join("broken");
        std::fs::create_dir(&broken).unwrap();
        let manifest = broken.join("app.json");
        std::os::unix::fs::symlink("missing.json", &manifest).unwrap();
        write_valid_manifest(&start.join(".alpackages"), "Cached");
        write_valid_manifest(&start.join("NODE_MODULES"), "Dependency");
        let nested = start.join("group/nested");
        write_valid_manifest(&nested, "Nested");

        // Discovery only scans immediate children. Opening the group finds its app.
        assert_eq!(find_project(&start.join("group")).unwrap().root, nested);
        assert!(matches!(
            find_project(start),
            Err(DiscoveryError::InvalidAppJson { path, .. }) if path == manifest
        ));

        let valid = start.join("valid");
        write_valid_manifest(&valid, "Valid");
        assert_eq!(find_project(start).unwrap().root, valid);
    }

    #[test]
    fn find_project_rejects_a_manifest_directory_before_selecting_a_child() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("app.json");
        std::fs::create_dir(&manifest).unwrap();
        write_valid_manifest(&tmp.path().join("child"), "Child");

        assert!(matches!(
            find_project(tmp.path()),
            Err(DiscoveryError::InvalidAppJson { path, error })
                if path == manifest && error.contains("not a regular file")
        ));
    }

    /// The start directory's own malformed manifest is the user's project and
    /// stays a hard error; when nothing valid exists anywhere, a recorded
    /// manifest error is reported instead of a bare "no project found".
    #[test]
    fn find_project_reports_manifest_errors_when_nothing_valid_exists() {
        let tmp = tempdir();
        let start = tmp.join("direct");
        std::fs::create_dir_all(&start).unwrap();
        std::fs::write(start.join("app.json"), "{ nope").unwrap();
        assert!(matches!(
            find_project(&start),
            Err(DiscoveryError::InvalidAppJson { .. })
        ));

        let tmp2 = tempdir();
        let start2 = tmp2.join("workspace");
        std::fs::create_dir_all(&start2).unwrap();
        let broken = start2.join("only-broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("app.json"), "{ nope").unwrap();
        assert!(matches!(
            find_project(&start2),
            Err(DiscoveryError::InvalidAppJson { .. })
        ));
    }

    /// A stray malformed `app.json` *above* the start directory (the classic
    /// `$HOME/app.json`) belongs to no project of ours. When the start
    /// directory holds no AL project at all, discovery must still report
    /// `NoProjectFound` — the workspace's syntax-only fallback keys off that
    /// variant, and reporting `InvalidAppJson` instead made opening any plain
    /// folder below such a stray file fail outright.
    #[test]
    fn find_project_ignores_malformed_ancestor_manifest_when_nothing_is_found() {
        let tmp = tempdir();
        std::fs::write(tmp.join("app.json"), "{ not json at all").unwrap();
        let start = tmp.join("just-some-folder");
        std::fs::create_dir_all(start.join("src")).unwrap();

        match find_project(&start) {
            Err(DiscoveryError::NoProjectFound { .. }) => {}
            other => panic!("expected NoProjectFound, got {other:?}"),
        }
    }

    /// Dangling `.app` symlinks (or symlinks to directories) must be skipped
    /// with a warning instead of entering the package list, where the atomic
    /// batch load would fail on them.
    #[cfg(unix)]
    #[test]
    fn scan_package_folders_skips_dangling_and_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir();
        let folder = tmp.join(".alpackages");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Real.app"), b"NAVX").unwrap();
        symlink(tmp.join("missing-target.app"), folder.join("Dangling.app")).unwrap();
        let dir_target = tmp.join("a-directory.app");
        std::fs::create_dir_all(&dir_target).unwrap();
        symlink(&dir_target, folder.join("DirLink.app")).unwrap();
        // A symlink to a real file is still accepted.
        symlink(folder.join("Real.app"), folder.join("GoodLink.app")).unwrap();

        let packages =
            scan_package_folders(std::slice::from_ref(&folder), &[], VersionSelection::Newest)
                .expect("scan must not fail");
        let names: Vec<String> = packages
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"Real.app".to_string()));
        assert!(names.contains(&"GoodLink.app".to_string()));
        assert!(!names.contains(&"Dangling.app".to_string()));
        assert!(!names.contains(&"DirLink.app".to_string()));
    }

    #[test]
    fn test_app_json_oversize_is_rejected() {
        // Regression: pathological app.json should be refused before
        // `read_to_string` allocates. A 1 MiB cap is two orders of magnitude
        // past any legitimate manifest we've seen.
        let tmp = tempdir();
        let project_dir = tmp.join("oversize-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        // 2 MiB of valid JSON wrapping: well past the 1 MiB cap.
        let huge = format!(
            r#"{{"id":"00000000-0000-0000-0000-000000000000","name":"Test","publisher":"Test","version":"1.0.0.0","_pad":"{}"}}"#,
            "x".repeat(2 * 1024 * 1024)
        );
        std::fs::write(project_dir.join("app.json"), huge).unwrap();

        let result = try_load_project(&project_dir);
        assert!(result.is_err(), "oversize app.json must be rejected");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("refusing to parse"),
            "error must mention size refusal: {err}"
        );
    }

    #[test]
    fn test_app_json_at_cap_is_accepted() {
        // Manifests just under the cap should still load — we don't want the
        // size guard to clip legitimate (if unusual) projects.
        let tmp = tempdir();
        let project_dir = tmp.join("just-under-cap-project");
        std::fs::create_dir_all(&project_dir).unwrap();
        // ~512 KiB of padding well within the 1 MiB cap.
        let manifest = format!(
            r#"{{"id":"00000000-0000-0000-0000-000000000000","name":"Test","publisher":"Test","version":"1.0.0.0","_pad":"{}"}}"#,
            "x".repeat(512 * 1024)
        );
        std::fs::write(project_dir.join("app.json"), manifest).unwrap();

        let result = try_load_project(&project_dir);
        assert!(
            result.is_ok(),
            "manifest under the cap must load: {result:?}"
        );
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn app_json_of_exactly_the_cap_loads_and_one_byte_more_is_refused() {
        let manifest = r#"{"id":"00000000-0000-0000-0000-000000000000","name":"Test","publisher":"Test","version":"1.0.0.0"}"#;
        let padded = |length: u64| {
            let spaces = " ".repeat(length as usize - manifest.len());
            format!("{manifest}{spaces}")
        };
        let project = tempdir();

        std::fs::write(project.join("app.json"), padded(MAX_APP_JSON_BYTES)).unwrap();
        assert!(load_app_manifest(&project).is_ok(), "a manifest at the cap");

        std::fs::write(project.join("app.json"), padded(MAX_APP_JSON_BYTES + 1)).unwrap();
        let error = load_app_manifest(&project).unwrap_err().to_string();
        assert!(error.contains("refusing to parse"), "{error}");
    }

    /// What `load_app_manifest` gives for each way a file meets a 96 byte
    /// cap. The growth case links `app.json` to `/proc/self/status`, a
    /// regular file whose size reads as 0 and whose text is longer than the
    /// cap, so only the limit on the read itself refuses it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_manifest_load_keeps_to_a_small_cap() {
        use std::sync::mpsc;
        use std::time::Duration;

        enum Shape {
            Bytes(u64),
            GrowsAfterOpen,
            Fifo,
        }
        const CAP: u64 = 96;
        let manifest = r#"{"id":"x","name":"Capped","publisher":"P","version":"1.0.0.0"}"#;
        let cases = [
            ("under the cap", Shape::Bytes(CAP - 1), None),
            ("at the cap", Shape::Bytes(CAP), None),
            (
                "one over",
                Shape::Bytes(CAP + 1),
                Some("is 97 bytes, refusing to parse (cap = 96 bytes)"),
            ),
            (
                "growth after open",
                Shape::GrowsAfterOpen,
                Some("holds more bytes than the cap, refusing to parse (cap = 96 bytes)"),
            ),
            ("a FIFO", Shape::Fifo, Some("path is not a regular file")),
        ];
        for (label, shape, refusal) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.json");
            match shape {
                Shape::Bytes(length) => {
                    let spaces = " ".repeat(length as usize - manifest.len());
                    std::fs::write(&path, format!("{manifest}{spaces}")).unwrap();
                }
                Shape::GrowsAfterOpen => {
                    std::os::unix::fs::symlink("/proc/self/status", &path).unwrap();
                }
                Shape::Fifo => make_fifo(&path),
            }
            let root = dir.path().to_path_buf();
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(load_app_manifest_capped(&root, CAP));
            });
            let result = receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{label}: the load waited"));
            match refusal {
                None => {
                    let app = result.unwrap_or_else(|error| panic!("{label}: {error}"));
                    assert_eq!(app.name, "Capped", "{label}");
                }
                Some(reason) => {
                    let error = result.err().unwrap_or_else(|| panic!("{label}: loaded"));
                    match &error {
                        DiscoveryError::InvalidAppJson { path: named, .. } => {
                            assert_eq!(named, &path, "{label}")
                        }
                        other => panic!("{label}: {other:?}"),
                    }
                    let text = error.to_string();
                    assert!(text.contains(reason), "{label}: {text}");
                }
            }
        }
    }

    /// A FIFO at `path`.
    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // Safety: `name` is a NUL terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    /// What `work` returns, or `None` when it has not returned after three
    /// seconds. A read that waits on a FIFO leaves its thread behind and fails
    /// the test where the test would otherwise hang.
    #[cfg(unix)]
    fn answer_within_three_seconds<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(3))
            .ok()
    }

    /// A clone can ship `app.json` as a link to a FIFO. The length seen through
    /// the link is 0 and a plain read waits for a writer, so every process that
    /// loads the manifest before the project is trusted would stall.
    #[cfg(unix)]
    #[test]
    fn a_link_at_app_json_to_a_fifo_is_refused_instead_of_read() {
        let project = tempdir();
        make_fifo(&project.join("pipe"));
        std::os::unix::fs::symlink("pipe", project.join("app.json")).unwrap();

        let root = project.clone();
        let answer = answer_within_three_seconds(move || {
            load_app_manifest(&root)
                .map(|_| ())
                .map_err(|error| error.to_string())
        });

        let error = answer
            .expect("the load returned instead of waiting on the FIFO")
            .expect_err("a FIFO is not a manifest");
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_app_json_to_a_regular_file_inside_the_project_still_loads() {
        let project = tempdir();
        write_valid_manifest(&project.join("manifests"), "Linked");
        std::os::unix::fs::symlink("manifests/app.json", project.join("app.json")).unwrap();

        let manifest = load_app_manifest(&project).expect("a link to a regular file loads");
        assert_eq!(manifest.name, "Linked");
    }

    #[test]
    fn app_json_comments_preserve_range_checks_and_discovery_errors() {
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("app.json");
        let manifest = r#"{
            // project identity
            "id":"aaaaaaaa-1111-2222-3333-444444444444","name":"Test",
            "publisher":"Test","version":"1.0.0.0",
            "idRanges":[{"from":50100, /* inclusive */ "to":50199},],
        }"#;
        std::fs::write(&path, manifest).unwrap();
        assert_eq!(load_app_manifest(project.path()).unwrap().name, "Test");
        assert_eq!(load_id_ranges(project.path()), Some(vec![(50100, 50199)]));
        std::fs::write(&path, manifest.replacen('{', r#"{"name":"Other","#, 1)).unwrap();
        assert!(load_app_manifest(project.path()).is_err());
        std::fs::write(&path, format!("{manifest} /*")).unwrap();
        assert!(load_app_manifest(project.path()).is_err());
        assert!(load_id_ranges(project.path()).is_none());
    }

    #[test]
    fn app_json_with_a_bom_loads() {
        let project = tempdir();
        let manifest = r#"{"id":"00000000-0000-0000-0000-000000000000","name":"Test","publisher":"Test","version":"1.0.0.0","idRange":{"from":50000,"to":50099}}"#;
        std::fs::write(project.join("app.json"), format!("\u{feff}{manifest}")).unwrap();

        let loaded = load_app_manifest(&project).expect("a BOM-prefixed manifest loads");
        assert_eq!(loaded.name, "Test");
        assert_eq!(load_id_ranges(&project), Some(vec![(50000, 50099)]));
    }

    #[test]
    fn nuget_feeds_with_source_come_before_the_feeds_microsofts_client_lists() {
        // fixture source: NuGetPackageDownloader.cs:47 and :49 in
        // Deployment/Microsoft.Dynamics.Nav.Deployment.ReferenceDownloader.
        let feeds: Vec<(String, bool)> = nuget_feeds()
            .into_iter()
            .map(|feed| {
                let id = feed.index_url.split("/_packaging/").nth(1).unwrap();
                let id = id.strip_suffix("/nuget/v3/index.json").unwrap();
                (id.to_string(), feed.microsoft_source)
            })
            .collect();
        let expected = [
            ("MSAppsV2", true),
            ("MSApps", true),
            ("MSSymbolsV2", false),
            ("AppSourceSymbols", false),
            ("MSSymbols", false),
        ];
        assert_eq!(feeds, expected.map(|(id, source)| (id.to_string(), source)));
    }

    #[test]
    fn test_all_dependencies_includes_implicit() {
        let project = AlProject {
            root: PathBuf::from("/tmp/fake"),
            app_json: AppManifest {
                id: "00000000-0000-0000-0000-000000000000".into(),
                name: "Test".into(),
                publisher: "Test".into(),
                version: "1.0.0.0".into(),
                dependencies: vec![],
                application: Some("25.0.0.0".into()),
                platform: Some("25.0.0.0".into()),
                runtime: None,
            },
            packages_dir: PathBuf::from("/tmp/fake/.alpackages"),
            packages: vec![],
            server_configs: vec![],
            launch_config_error: None,
        };
        assert!(project.all_dependencies().len() >= 5);
    }

    #[test]
    fn implicit_system_version_uses_application_release_not_platform_floor() {
        let manifest = AppManifest {
            id: String::new(),
            name: "Test".into(),
            publisher: "Test".into(),
            version: "1.0.0.0".into(),
            dependencies: vec![],
            application: Some("28.1.49838.0".into()),
            platform: Some("1.0.0.0".into()),
            runtime: None,
        };

        assert_eq!(
            implicit_system_version(&manifest).as_deref(),
            Some("28.0.0.0")
        );
    }

    #[test]
    fn implicit_system_version_uses_platform_for_system_only_project() {
        let manifest = AppManifest {
            id: String::new(),
            name: "Test".into(),
            publisher: "Test".into(),
            version: "1.0.0.0".into(),
            dependencies: vec![],
            application: None,
            platform: Some("24.3.0.0".into()),
            runtime: None,
        };

        assert_eq!(
            implicit_system_version(&manifest).as_deref(),
            Some("24.0.0.0")
        );
    }

    #[test]
    fn implicit_system_version_does_not_invent_current_release_for_bad_input() {
        let manifest = AppManifest {
            id: String::new(),
            name: "Test".into(),
            publisher: "Test".into(),
            version: "1.0.0.0".into(),
            dependencies: vec![],
            application: Some("not-a-version".into()),
            platform: Some("also-invalid".into()),
            runtime: None,
        };

        assert_eq!(
            implicit_system_version(&manifest).as_deref(),
            Some("also-invalid")
        );
    }

    #[test]
    fn symbol_settings_resolve_relative_paths_and_scan_all_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let cache = root.join("custom-cache");
        let local = root.join("vendor-symbols");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(cache.join("Microsoft_System_27.0.0.0.app"), b"cache").unwrap();
        std::fs::write(local.join("Vendor_Library_1.0.0.0.APP"), b"local").unwrap();

        let mut project = AlProject {
            root: root.clone(),
            app_json: AppManifest {
                id: "00000000-0000-0000-0000-000000000000".into(),
                name: "Test".into(),
                publisher: "Test".into(),
                version: "1.0.0.0".into(),
                dependencies: vec![],
                application: None,
                platform: None,
                runtime: None,
            },
            packages_dir: root.join(".alpackages"),
            packages: vec![],
            server_configs: vec![],
            launch_config_error: None,
        };
        let config = AlConfig {
            package_cache_path: Some(PathBuf::from("custom-cache")),
            app_local_folder_paths: vec![PathBuf::from("vendor-symbols")],
            ..AlConfig::default()
        };

        project
            .apply_symbol_settings(&config)
            .expect("configured package folders");

        assert_eq!(project.packages_dir, cache);
        assert_eq!(project.packages.len(), 2);
        assert!(project.packages.iter().any(|path| path.starts_with(&local)));
    }

    #[test]
    fn configured_symbol_packages_do_not_require_a_parseable_manifest() {
        let root = tempdir();
        let cache = root.join(".alpackages");
        std::fs::create_dir_all(&cache).unwrap();
        let package = cache.join("Vendor_Library_1.0.0.0.app");
        std::fs::write(&package, b"package").unwrap();
        std::fs::write(root.join("app.json"), "{ definitely not json").unwrap();

        let selection = configured_symbol_packages(&root, &AlConfig::default())
            .expect("package discovery is independent of manifest validation");

        assert_eq!(selection.packages_dir, cache);
        assert_eq!(selection.packages, vec![package]);
    }

    #[test]
    fn symbol_settings_prefer_newest_version_across_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let primary = root.join(".alpackages");
        let local = root.join("local");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(primary.join("Vendor_App_1.0.0.0.app"), b"old").unwrap();
        let newest = local.join("Vendor_App_2.0.0.0.app");
        std::fs::write(&newest, b"new").unwrap();

        let mut project = AlProject {
            root: root.to_path_buf(),
            app_json: AppManifest {
                id: String::new(),
                name: "Test".into(),
                publisher: "Test".into(),
                version: "1.0.0.0".into(),
                dependencies: vec![],
                application: None,
                platform: None,
                runtime: None,
            },
            packages_dir: primary,
            packages: vec![],
            server_configs: vec![],
            launch_config_error: None,
        };
        project
            .apply_symbol_settings(&AlConfig {
                app_local_folder_paths: vec![local],
                ..AlConfig::default()
            })
            .expect("configured package folders");

        assert_eq!(project.packages, vec![newest]);
    }

    #[test]
    fn package_cache_wins_for_identical_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let primary = root.join(".alpackages");
        let local = root.join("local");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        let primary_app = primary.join("Vendor_App_1.0.0.0.app");
        std::fs::write(&primary_app, b"primary").unwrap();
        std::fs::write(local.join("Vendor_App_1.0.0.0.app"), b"duplicate").unwrap();

        let result =
            scan_package_folders(&[primary, local], &[], VersionSelection::Newest).unwrap();
        assert_eq!(result, vec![primary_app]);
    }

    /// A debug configuration file is needed to connect to a BC server and by
    /// nothing else. When it will not parse the project still loads, so symbol
    /// queries keep working and the problem travels in `launch_config_error`.
    #[test]
    fn malformed_launch_config_loads_the_project_and_records_the_problem() {
        let root = tempdir();
        std::fs::write(
            root.join("app.json"),
            r#"{
                "id":"00000000-0000-0000-0000-000000000000",
                "name":"Test",
                "publisher":"Test",
                "version":"1.0.0.0"
            }"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".zed")).unwrap();
        std::fs::write(root.join(".zed/debug.json"), "{not json").unwrap();

        let project = try_load_project(&root)
            .expect("an unreadable debug configuration must not fail discovery")
            .expect("app.json is present, so a project is found");
        assert!(project.server_configs.is_empty());
        let reported = project
            .launch_config_error
            .expect("the parse failure must be reported");
        assert!(
            reported.contains("debug.json"),
            "the message must name the file: {reported}"
        );
    }

    #[test]
    fn project_files_fingerprint_moves_with_the_manifest_and_debug_files() {
        let root = tempdir();
        let manifest = root.join("app.json");
        std::fs::write(&manifest, r#"{"application":"25.0.0.0"}"#).unwrap();
        let first = project_files_fingerprint(&root);
        assert_eq!(project_files_fingerprint(&root), first, "nothing changed");

        // Same length, so only the content tells the two apart.
        std::fs::write(&manifest, r#"{"application":"26.0.0.0"}"#).unwrap();
        let edited = project_files_fingerprint(&root);
        assert_ne!(edited, first, "a same-length app.json edit");

        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(root.join(".vscode/launch.json"), "{}").unwrap();
        let launch_added = project_files_fingerprint(&root);
        assert_ne!(launch_added, edited, "a launch.json written");

        std::fs::create_dir_all(root.join(".zed")).unwrap();
        std::fs::write(root.join(".zed/debug.json"), "[]").unwrap();
        assert_ne!(
            project_files_fingerprint(&root),
            launch_added,
            "a debug.json written"
        );
    }

    /// The fingerprint opens `app.json` and the two debug files. A link the
    /// repository ships at one of them to a FIFO must not make a daemon wait
    /// before each request. Such a file counts as absent.
    #[cfg(unix)]
    #[test]
    fn project_files_fingerprint_does_not_wait_on_a_fifo_at_a_file_it_reads() {
        for (relative, target) in [
            ("app.json", "pipe"),
            (".zed/debug.json", "../pipe"),
            (".vscode/launch.json", "../pipe"),
        ] {
            let project = tempdir();
            make_fifo(&project.join("pipe"));
            let link = project.join(relative);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &link).unwrap();

            let root = project.clone();
            let with_link = answer_within_three_seconds(move || project_files_fingerprint(&root))
                .unwrap_or_else(|| panic!("the fingerprint waited on a FIFO at {relative}"));

            std::fs::remove_file(&link).unwrap();
            assert_eq!(
                with_link,
                project_files_fingerprint(&project),
                "a FIFO at {relative} counts as an absent file"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn project_files_fingerprint_reads_through_a_link_to_a_regular_file() {
        let project = tempdir();
        let target = project.join("manifest.json");
        std::fs::write(&target, r#"{"application":"25.0.0.0"}"#).unwrap();
        std::os::unix::fs::symlink("manifest.json", project.join("app.json")).unwrap();
        let first = project_files_fingerprint(&project);

        std::fs::write(&target, r#"{"application":"26.0.0.0"}"#).unwrap();
        assert_ne!(project_files_fingerprint(&project), first);
    }

    #[test]
    fn package_folders_fingerprint_moves_with_the_packages_and_the_folders() {
        let root = tempdir();
        let config = AlConfig::default();
        let stamp = || package_folders_fingerprint(&root, &config);
        let missing = stamp();
        assert_eq!(stamp(), missing, "nothing changed");

        let packages = root.join(".alpackages");
        std::fs::create_dir_all(&packages).unwrap();
        let empty = stamp();
        assert_ne!(empty, missing, "the folder created");

        std::fs::write(packages.join("download.tmp"), "partial").unwrap();
        assert_eq!(stamp(), empty, "a file that is not a package");

        let first = packages.join("Tests_First_1.0.0.0.app");
        std::fs::write(&first, "first").unwrap();
        let copied = stamp();
        assert_ne!(copied, empty, "a package copied in");

        std::fs::write(&first, "first, rewritten").unwrap();
        let rewritten = stamp();
        assert_ne!(rewritten, copied, "a package rewritten in place");

        std::fs::rename(&first, packages.join("Tests_First_1.0.0.1.app")).unwrap();
        let renamed = stamp();
        assert_ne!(renamed, rewritten, "a package renamed");

        let local = root.join("vendor-symbols");
        std::fs::create_dir_all(&local).unwrap();
        let with_local = AlConfig {
            app_local_folder_paths: vec![PathBuf::from("vendor-symbols")],
            ..AlConfig::default()
        };
        let local_listed = package_folders_fingerprint(&root, &with_local);
        assert_ne!(local_listed, renamed, "a folder added to the settings");
        std::fs::write(local.join("Vendor.app"), "vendor").unwrap();
        assert_ne!(
            package_folders_fingerprint(&root, &with_local),
            local_listed,
            "a package in a folder from the settings"
        );
    }

    #[test]
    fn failed_symbol_settings_update_retains_previous_generation() {
        let root = tempdir();
        let previous_dir = root.join(".alpackages");
        std::fs::create_dir_all(&previous_dir).unwrap();
        let previous_package = previous_dir.join("Previous_App_1.0.0.0.app");
        std::fs::write(&previous_package, b"previous").unwrap();
        let invalid_dir = root.join("not-a-directory");
        std::fs::write(&invalid_dir, b"file").unwrap();

        let mut project = AlProject {
            root: root.clone(),
            app_json: AppManifest {
                id: String::new(),
                name: "Test".into(),
                publisher: "Test".into(),
                version: "1.0.0.0".into(),
                dependencies: vec![],
                application: None,
                platform: None,
                runtime: None,
            },
            packages_dir: previous_dir.clone(),
            packages: vec![previous_package.clone()],
            server_configs: vec![],
            launch_config_error: None,
        };

        let error = project
            .apply_symbol_settings(&AlConfig {
                package_cache_path: Some(invalid_dir),
                ..AlConfig::default()
            })
            .expect_err("non-directory package path must fail");
        assert!(matches!(error, DiscoveryError::PackageFolder { .. }));
        assert_eq!(project.packages_dir, previous_dir);
        assert_eq!(project.packages, vec![previous_package]);
    }

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("al-project-test-{}-{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
