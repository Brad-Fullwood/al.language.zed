//! The project files `app.json` names: the logo, the screenshots and the files
//! of the resource folders.
//!
//! [`declared_files`] finds them and says what is wrong with them before any
//! part of a package is written. Codes, messages and limits are the ones
//! `PackagedResourceHelper` in Microsoft.Dynamics.Nav.CodeAnalysis.dll
//! 18.0.43.1464 applies. `ALN0108` marks what alc packs under a wrong name,
//! stops on with an exception or reads from outside the project.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use al_types::app_json::{AppJson, Problem, ProblemKind};
use serde::Serialize;

use crate::assemble::project_relative_resource_path;
use crate::capped_read::{read_regular_file_capped, MAX_RESOURCE_FILE_BYTES};
use crate::package::encode_entry_path;
use crate::EmitError;

const MB: u64 = 1024 * 1024;
const MAX_FILE_BYTES: u64 = 16 * MB;
const MAX_FOLDER_BYTES: u64 = 128 * MB;
const MAX_FOLDER_FILES: usize = 256;
const MAX_NAME_LENGTH: usize = 250;

const PROHIBITED_EXTENSIONS: &[&str] = &[
    "ade", "adp", "asp", "bas", "bat", "chm", "cmd", "com", "cpl", "csh", "dll", "exe", "fxp",
    "gadget", "hlp", "hta", "inf", "ins", "isp", "its", "js", "jse", "ksh", "lnk", "mad", "maf",
    "mag", "mam", "maq", "mar", "mas", "mat", "mau", "mav", "maw", "mda", "mdb", "mde", "mdt",
    "mdw", "mdz", "msc", "msi", "msp", "mst", "ops", "pcd", "pif", "prf", "prg", "ps1", "psm1",
    "pst", "reg", "scf", "scr", "sct", "shb", "shs", "url", "vb", "vbe", "vbs", "vsmacros", "vss",
    "vst", "vsw", "ws", "wsc", "wsf", "wsh",
];

/// A file to pack. `name` is the file name of an image, and the path below the
/// declared folder of a resource.
#[derive(Debug)]
pub(crate) struct DeclaredFile {
    pub name: String,
    path: PathBuf,
}

impl DeclaredFile {
    /// The package entry of the file in the top folder `part`.
    pub fn entry(&self, part: &str) -> Result<(String, Vec<u8>), EmitError> {
        let content =
            read_regular_file_capped(&self.path, MAX_RESOURCE_FILE_BYTES, "app.json file")?;
        Ok((format!("{part}/{}", encode_entry_path(&self.name)), content))
    }
}

#[derive(Debug)]
pub(crate) struct Resource {
    pub file: DeclaredFile,
    pub is_public: bool,
}

#[derive(Debug, Default)]
pub(crate) struct DeclaredFiles {
    pub logo: Option<DeclaredFile>,
    /// One per declared entry. alc packs one file per name, the first.
    pub screenshots: Vec<DeclaredFile>,
    /// `None` when `app.json` has no resource folder field. An empty list
    /// still has a `PackagedResources.json`.
    pub resources: Option<Vec<Resource>>,
}

/// The files `app` declares, and the problems that stop the build. Folders
/// keep their declared order, the private ones first, and the files of a
/// folder are sorted by name.
pub(crate) fn declared_files(app: &AppJson, project_root: &Path) -> (DeclaredFiles, Vec<Problem>) {
    let mut finder = Finder {
        root: project_root.to_path_buf(),
        resolved_root: project_root.canonicalize().unwrap_or_default(),
        limited: !app.publisher.eq_ignore_ascii_case("Microsoft"),
        problems: Vec::new(),
    };
    let files = DeclaredFiles {
        logo: match app.logo.as_str() {
            "" => None,
            logo => finder.image("logo", logo),
        },
        screenshots: app
            .screenshots
            .iter()
            .filter_map(|path| finder.image("screenshots", path))
            .collect(),
        resources: finder.resources(app),
    };
    (files, finder.problems)
}

struct Finder {
    root: PathBuf,
    resolved_root: PathBuf,
    /// alc applies the limits on size and count to other publishers than
    /// Microsoft.
    limited: bool,
    problems: Vec<Problem>,
}

impl Finder {
    fn error(&mut self, code: &'static str, path: &str, message: String) {
        self.problems.push(Problem {
            path: path.to_string(),
            kind: ProblemKind::Error,
            code,
            message,
        });
    }

    /// `declared` as a path below the project, without `.` components.
    fn relative(&mut self, field: &str, declared: &str) -> Option<PathBuf> {
        match project_relative_resource_path(declared, "declared") {
            Ok(relative) => Some(relative),
            Err(_) => {
                self.error(
                    "ALN0108",
                    field,
                    format!(
                        "'{field}' names '{declared}', which is not a path inside the project. The native build packs files of the project only."
                    ),
                );
                None
            }
        }
    }

    /// The file or folder behind `path`, when it is in the project.
    fn resolved(&mut self, field: &str, path: &Path) -> Option<PathBuf> {
        let resolved = path.canonicalize().ok()?;
        if resolved.starts_with(&self.resolved_root) {
            return Some(resolved);
        }
        self.error(
            "ALN0108",
            field,
            format!(
                "'{field}' reaches '{}' through a link that leaves the project. The native build packs files of the project only.",
                self.shown(path)
            ),
        );
        None
    }

    /// `path` the way alc names a file of the project: `/assets/x.txt`.
    fn shown(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        format!("/{}", relative.to_string_lossy())
    }

    fn check_name(&mut self, field: &str, path: &Path, name: &str) {
        if name.contains(['#', '?', ':', '\\']) {
            self.error(
                "ALN0108",
                field,
                format!(
                    "'{field}' names the file '{}'. A package can not hold a file with '#', '?', ':' or '\\' in its name.",
                    self.shown(path)
                ),
            );
        }
    }

    fn image(&mut self, field: &'static str, declared: &str) -> Option<DeclaredFile> {
        // alc reads a blank path as a file it does not find.
        let found = match declared.trim().is_empty() {
            true => None,
            false => {
                let relative = self.relative(field, declared)?;
                let path = self.root.join(relative);
                match path.is_file() {
                    true => Some(path),
                    false => None,
                }
            }
        };
        let Some(path) = found else {
            self.error(
                "AL1001",
                field,
                format!("Source file '{declared}' could not be found"),
            );
            return None;
        };
        let resolved = self.resolved(field, &path)?;
        let name = path.file_name()?.to_str()?.to_string();
        self.check_name(field, &path, &name);
        Some(DeclaredFile {
            name,
            path: resolved,
        })
    }

    fn resources(&mut self, app: &AppJson) -> Option<Vec<Resource>> {
        let folders = [
            ("resourceFolders", &app.resource_folders, false),
            ("publicResourceFolders", &app.public_resource_folders, true),
        ];
        if folders.iter().all(|(_, folders, _)| folders.is_none()) {
            return None;
        }
        let mut resources = Vec::new();
        for (field, folders, is_public) in folders {
            for folder in folders.iter().flatten() {
                for file in self.folder(field, folder) {
                    resources.push(Resource { file, is_public });
                }
            }
        }
        self.check_unique(&resources);
        Some(resources)
    }

    fn check_unique(&mut self, resources: &[Resource]) {
        let mut seen: HashMap<String, &str> = HashMap::new();
        let mut reported = HashSet::new();
        for resource in resources {
            let name = resource.file.name.as_str();
            let Some(first) = seen.get(&name.to_lowercase()).copied() else {
                seen.insert(name.to_lowercase(), name);
                continue;
            };
            if !reported.insert(name) {
                continue;
            }
            if first == name {
                self.error(
                    "AL0862",
                    "resourceFolders",
                    format!("There are multiple resources with the name {name}."),
                );
            } else {
                self.error(
                    "ALN0108",
                    "resourceFolders",
                    format!(
                        "The resources '{first}' and '{name}' have names that differ only in case. A package holds one of them."
                    ),
                );
            }
        }
    }

    fn folder(&mut self, field: &'static str, declared: &str) -> Vec<DeclaredFile> {
        let Some(relative) = self.relative(field, declared) else {
            return Vec::new();
        };
        if declared.ends_with(['/', '\\']) {
            self.error(
                "ALN0108",
                field,
                format!(
                    "'{field}' names '{declared}'. alc drops the first letter of every file name for a folder that ends with a slash. Write the folder without it."
                ),
            );
            return Vec::new();
        }
        let folder = self.root.join(relative);
        if !folder.is_dir() {
            self.error(
                "AL0863",
                field,
                format!("The folder '{declared}' does not exist."),
            );
            return Vec::new();
        }
        if self.resolved(field, &folder).is_none() {
            return Vec::new();
        }
        let files = self.walk(field, &folder);
        self.check_files(field, &files);
        files.into_iter().map(|(file, _)| file).collect()
    }

    /// The files below `folder` with their sizes.
    fn walk(&mut self, field: &str, folder: &Path) -> Vec<(DeclaredFile, u64)> {
        let mut files = Vec::new();
        let mut open = vec![folder.to_path_buf()];
        while let Some(directory) = open.pop() {
            let entries = std::fs::read_dir(&directory)
                .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>());
            let entries = match entries {
                Ok(entries) => entries,
                Err(error) => {
                    let shown = self.shown(&directory);
                    self.error(
                        "ALN0108",
                        field,
                        format!("Reading '{shown}' failed: {error}"),
                    );
                    continue;
                }
            };
            for path in entries.iter().map(|entry| entry.path()) {
                let is_link = path.is_symlink();
                if path.is_dir() && !is_link {
                    open.push(path);
                    continue;
                }
                // A link without a target has no problem yet and gets one below.
                if is_link && self.resolved(field, &path).is_none() && path.exists() {
                    continue;
                }
                let size = std::fs::metadata(&path)
                    .ok()
                    .filter(|metadata| metadata.is_file())
                    .map(|metadata| metadata.len());
                let name = path
                    .strip_prefix(folder)
                    .ok()
                    .and_then(Path::to_str)
                    .map(|name| name.replace(std::path::MAIN_SEPARATOR, "/"));
                let (Some(size), Some(name)) = (size, name) else {
                    let shown = self.shown(&path);
                    self.error(
                        "ALN0108",
                        field,
                        format!(
                            "The native build can not pack '{shown}'. A resource is a file with a UTF-8 name, and a link in a resource folder leads to a file."
                        ),
                    );
                    continue;
                };
                files.push((DeclaredFile { name, path }, size));
            }
        }
        files.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
        files
    }

    fn check_files(&mut self, field: &str, files: &[(DeclaredFile, u64)]) {
        if self.limited && files.len() > MAX_FOLDER_FILES {
            self.error(
                "AL0861",
                field,
                format!(
                    "There are too many resources included in the app file. Only up to {MAX_FOLDER_FILES} resources can be added. Currently there are {} resources.",
                    files.len()
                ),
            );
        }
        let megabytes = |bytes: u64| bytes as f64 / MB as f64;
        for (file, size) in files {
            let shown = self.shown(&file.path);
            let extension = file
                .path
                .file_name()
                .and_then(|name| name.to_str()?.rsplit_once('.'))
                .map_or("", |(_, extension)| extension);
            if extension.is_empty()
                || PROHIBITED_EXTENSIONS
                    .iter()
                    .any(|prohibited| extension.eq_ignore_ascii_case(prohibited))
            {
                self.error(
                    "AL0859",
                    field,
                    format!("The resource file {shown} has a prohibited filetype."),
                );
            }
            if *size == 0 {
                self.error(
                    "AL0866",
                    field,
                    format!(
                        "The resource '{shown}' is empty. Resources cannot be zero-byte files."
                    ),
                );
            }
            if self.limited && *size > MAX_FILE_BYTES {
                self.error(
                    "AL0857",
                    field,
                    format!(
                        "The size of resource file '{shown}' exceeds the maximum allowed size limit of '{}' MB. File size: '{}' MB",
                        MAX_FILE_BYTES / MB,
                        megabytes(*size)
                    ),
                );
            }
            // .NET counts UTF-16 units.
            if file.name.encode_utf16().count() > MAX_NAME_LENGTH {
                self.error(
                    "AL0860",
                    field,
                    format!(
                        "The path for resource file {shown} is too long. The total combined length of the filename in addition to the directory structure starting from the \".resources\" folder must be shorter than {MAX_NAME_LENGTH} characters."
                    ),
                );
            }
            self.check_name(field, &file.path, &file.name);
        }
        let total = files.iter().map(|(_, size)| size).sum();
        if self.limited && total > MAX_FOLDER_BYTES {
            self.error(
                "AL0858",
                field,
                format!(
                    "The total size of all resource files exceeds the maximum allowed size limit of '{}' MB. Total size: '{}' MB.",
                    MAX_FOLDER_BYTES / MB,
                    megabytes(total)
                ),
            );
        }
    }
}

/// The package entries of the resources and their list.
pub(crate) fn resource_entries(
    resources: &[Resource],
) -> Result<Vec<(String, Vec<u8>)>, EmitError> {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Item<'a> {
        name: &'a str,
        /// alc writes null for every resource.
        content_hash: (),
        is_public: bool,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct List<'a> {
        packaged_resources: Vec<Item<'a>>,
        resource_name_to_hash_lookup: BTreeMap<&'a str, ()>,
    }
    let mut entries = resources
        .iter()
        .map(|resource| resource.file.entry("resources"))
        .collect::<Result<Vec<_>, _>>()?;
    let names = || resources.iter().map(|resource| resource.file.name.as_str());
    let list = List {
        packaged_resources: resources
            .iter()
            .zip(names())
            .map(|(resource, name)| Item {
                name,
                content_hash: (),
                is_public: resource.is_public,
            })
            .collect(),
        resource_name_to_hash_lookup: names().map(|name| (name, ())).collect(),
    };
    let list = serde_json::to_vec_pretty(&list)
        .map_err(|error| EmitError::Project(format!("writing PackagedResources.json: {error}")))?;
    entries.push(("PackagedResources.json".to_string(), list));
    Ok(entries)
}
