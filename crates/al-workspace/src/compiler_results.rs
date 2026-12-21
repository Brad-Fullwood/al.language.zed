//! The findings of the last project compiler pass, kept on disk so the next
//! start can show them while its own pass runs.
//!
//! An entry is used only when every input of the pass is the same as when it
//! was written:
//!
//! - the project root, stored in the entry and compared, so another project
//!   never reads it even if the data directory names collide
//! - the server build (version, executable size and modification time) and the
//!   bridge directory override, so a new build computes its own results
//! - the compiler (version, `alc.dll` and code analysis DLL size and time)
//! - the parsed settings, including the analyzer list as resolved
//! - every analyzer DLL the pass loads (size and time)
//! - the contents of every file at the project root other than `.al` files
//!   (`app.json`, ruleset and analyzer settings files) and of the ruleset the
//!   settings name
//! - every `.app` in the package cache (name, size and time)
//! - the set of project `.al` files and a SHA-256 of each one's text, the
//!   editor buffer for a file open at the start of the pass
//!
//! A single difference drops the whole entry. A finding in one file can
//! depend on another file, so results for the unchanged files are not kept
//! when any file changed.

use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use al_project::config::AlConfig;
use al_project::toolchain::AlToolchain;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::source_cache::{create_private_dir, create_private_file, private_to_this_user};

/// Raised when the stored layout or the meaning of an input changes.
const SCHEMA: u32 = 1;

const RESULTS_FILE: &str = "compiler-results.json";

/// A root file larger than this is identified by size and time, not content.
const MAX_HASHED_ROOT_FILE: u64 = 4 * 1024 * 1024;

/// What a project pass ran with. Two passes with equal inputs report the same
/// findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerPassInputs {
    schema: u32,
    root: PathBuf,
    /// SHA-256 over everything other than the `.al` files.
    settings: String,
    /// SHA-256 of each project `.al` file's text.
    files: BTreeMap<PathBuf, String>,
}

/// The settings side of a project pass.
pub struct CompilerPassSettings<'a> {
    pub config: &'a AlConfig,
    /// The analyzer entries the pass hands to the compiler.
    pub analyzers: &'a [String],
    pub package_cache: &'a Path,
    pub toolchain: &'a AlToolchain,
}

impl CompilerPassInputs {
    /// Read the inputs of a pass over `files` under `root`. `open` holds the
    /// editor buffers the pass uses in place of the files on disk. `None` when
    /// a project file cannot be read.
    pub fn read<S: Borrow<String>>(
        root: &Path,
        settings: &CompilerPassSettings<'_>,
        files: &[PathBuf],
        open: &HashMap<PathBuf, S>,
    ) -> Option<Self> {
        let mut hashes = BTreeMap::new();
        for path in files {
            let hash = match open.get(path) {
                Some(text) => sha256_hex(text.borrow().as_bytes()),
                None => sha256_hex(&fs::read(path).ok()?),
            };
            hashes.insert(path.clone(), hash);
        }
        for (path, text) in open {
            if path.starts_with(root) && is_al_file(path) {
                hashes
                    .entry(path.clone())
                    .or_insert_with(|| sha256_hex(text.borrow().as_bytes()));
            }
        }
        Some(Self {
            schema: SCHEMA,
            root: root.to_path_buf(),
            settings: settings_digest(root, settings),
            files: hashes,
        })
    }

    /// The project `.al` files the pass covered.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }
}

#[derive(Serialize)]
struct StoredRef<'a, T> {
    inputs: &'a CompilerPassInputs,
    results: &'a T,
}

#[derive(Deserialize)]
struct Stored<T> {
    inputs: CompilerPassInputs,
    results: T,
}

/// Write the results of a pass with `inputs` to the project's directory under
/// `data_dir`, the user data directory.
pub fn save_compiler_results<T: Serialize>(
    data_dir: &Path,
    inputs: &CompilerPassInputs,
    results: &T,
) -> std::io::Result<()> {
    let dir = crate::test_results::project_data_dir_under(data_dir, &inputs.root);
    save_in(&dir, inputs, results)
}

/// The results stored under `data_dir` when they were written for exactly
/// `inputs`.
pub fn load_compiler_results<T: DeserializeOwned>(
    data_dir: &Path,
    inputs: &CompilerPassInputs,
) -> Option<T> {
    let dir = crate::test_results::project_data_dir_under(data_dir, &inputs.root);
    load_in(&dir, inputs)
}

fn save_in<T: Serialize>(
    dir: &Path,
    inputs: &CompilerPassInputs,
    results: &T,
) -> std::io::Result<()> {
    create_private_dir(dir)?;
    private_to_this_user(dir, true)
        .map_err(|reason| std::io::Error::new(std::io::ErrorKind::PermissionDenied, reason))?;
    let marker = dir.join(crate::test_results::PROJECT_ROOT_MARKER);
    if !marker.exists() {
        fs::write(&marker, inputs.root.to_string_lossy().as_bytes())?;
    }
    let body = serde_json::to_vec(&StoredRef { inputs, results })?;
    let path = dir.join(RESULTS_FILE);
    let tmp_path = dir.join(format!("{RESULTS_FILE}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let written = (|| {
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(&body)?;
        file.sync_all()?;
        match fs::rename(&tmp_path, &path) {
            // Windows does not rename over an existing file.
            Err(_) if path.exists() => {
                fs::remove_file(&path)?;
                fs::rename(&tmp_path, &path)
            }
            result => result,
        }
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    written
}

fn load_in<T: DeserializeOwned>(dir: &Path, inputs: &CompilerPassInputs) -> Option<T> {
    let path = dir.join(RESULTS_FILE);
    if let Err(reason) = private_to_this_user(&path, false) {
        if path.exists() {
            tracing::warn!(path = %path.display(), reason, "compiler results: ignoring the file");
        }
        return None;
    }
    let stored: Stored<T> = match serde_json::from_slice(&fs::read(&path).ok()?) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::info!(%error, "compiler results: unreadable, ignored");
            return None;
        }
    };
    if stored.inputs != *inputs {
        tracing::info!(
            reason = stored.inputs.difference(inputs),
            "compiler results on disk are stale"
        );
        return None;
    }
    Some(stored.results)
}

impl CompilerPassInputs {
    fn difference(&self, now: &Self) -> &'static str {
        if self.schema != now.schema {
            "schema"
        } else if self.root != now.root {
            "project root"
        } else if self.settings != now.settings {
            "settings, analyzers, compiler or dependencies"
        } else {
            "project files"
        }
    }
}

fn settings_digest(root: &Path, settings: &CompilerPassSettings<'_>) -> String {
    let mut text = String::new();
    let mut line = |label: &str, value: &str| {
        text.push_str(label);
        text.push('|');
        text.push_str(value);
        text.push('\n');
    };
    line("version", env!("CARGO_PKG_VERSION"));
    let exe = std::env::current_exe().ok();
    line(
        "executable",
        &exe.as_deref().map(file_stamp).unwrap_or_default(),
    );
    line(
        "bridge override",
        &std::env::var("AL_BRIDGE_DIR").unwrap_or_default(),
    );
    let toolchain = settings.toolchain;
    line("compiler", &toolchain.version);
    line("alc", &file_stamp(&toolchain.alc));
    line("code analysis", &file_stamp(&toolchain.code_analysis));
    line(
        "config",
        &serde_json::to_string(settings.config).unwrap_or_default(),
    );
    line(
        "analyzer list set",
        if settings.config.code_analyzers_set {
            "yes"
        } else {
            "no"
        },
    );
    for analyzer in settings.analyzers {
        let path = Path::new(analyzer);
        let stamp = if path.is_absolute() {
            file_stamp(path)
        } else {
            String::new()
        };
        line(&format!("analyzer {analyzer}"), &stamp);
    }
    if let Ok(entries) = fs::read_dir(root) {
        let mut names: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && !is_al_file(path))
            .collect();
        names.sort();
        for path in names {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            line(&format!("root file {name}"), &content_stamp(&path));
        }
    }
    if let Some(rule_set) = &settings.config.rule_set_path {
        line("rule set", &content_stamp(&root.join(rule_set)));
    }
    line("package cache", &settings.package_cache.to_string_lossy());
    if let Ok(entries) = fs::read_dir(settings.package_cache) {
        let mut apps: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            })
            .collect();
        apps.sort();
        for path in apps {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            line(&format!("package {name}"), &file_stamp(&path));
        }
    }
    sha256_hex(text.as_bytes())
}

fn is_al_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
}

/// Size and modification time, or `missing`.
fn file_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_nanos())
                .unwrap_or_default();
            format!("{} {modified}", metadata.len())
        }
        Err(_) => "missing".to_string(),
    }
}

/// A hash of the contents, or the size and time of a large file.
fn content_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) if metadata.len() <= MAX_HASHED_ROOT_FILE => fs::read(path)
            .map(|bytes| sha256_hex(&bytes))
            .unwrap_or_else(|_| "unreadable".to_string()),
        Ok(_) => file_stamp(path),
        Err(_) => "missing".to_string(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Project {
        _dir: tempfile::TempDir,
        root: PathBuf,
        data: PathBuf,
        packages: PathBuf,
        toolchain: AlToolchain,
    }

    fn project() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        let packages = root.join(".alpackages");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&packages).unwrap();
        fs::write(root.join("app.json"), r#"{"id":"1","name":"Sample"}"#).unwrap();
        fs::write(root.join("src/A.Codeunit.al"), "codeunit 50100 A { }").unwrap();
        fs::write(root.join("src/B.Codeunit.al"), "codeunit 50101 B { }").unwrap();
        fs::write(packages.join("Base.app"), b"first").unwrap();
        let tools = dir.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        let tool = |name: &str| {
            let path = tools.join(name);
            fs::write(&path, name).unwrap();
            path
        };
        let analyzers = al_project::toolchain::AnalyzerPaths {
            code_cop: tool("CodeCop.dll"),
            app_source_cop: tool("AppSourceCop.dll"),
            ui_cop: tool("UICop.dll"),
            per_tenant_cop: tool("PerTenantCop.dll"),
            common: tool("Common.dll"),
            custom: Vec::new(),
        };
        let toolchain = AlToolchain {
            alc: tool("alc.dll"),
            aldoc: None,
            code_analysis: tool("CodeAnalysis.dll"),
            analyzers,
            dotnet_root: tools.clone(),
            version: "18.1".to_string(),
        };
        let data = dir.path().join("data");
        Project {
            _dir: dir,
            root,
            data,
            packages,
            toolchain,
        }
    }

    impl Project {
        fn files(&self) -> Vec<PathBuf> {
            let mut files = vec![
                self.root.join("src/A.Codeunit.al"),
                self.root.join("src/B.Codeunit.al"),
            ];
            files.retain(|path| path.exists());
            files
        }

        fn analyzer(&self) -> String {
            self.toolchain
                .analyzers
                .code_cop
                .to_string_lossy()
                .into_owned()
        }

        fn inputs_with(
            &self,
            config: &AlConfig,
            open: &HashMap<PathBuf, String>,
        ) -> CompilerPassInputs {
            let analyzers = [self.analyzer()];
            let settings = CompilerPassSettings {
                config,
                analyzers: &analyzers,
                package_cache: &self.packages,
                toolchain: &self.toolchain,
            };
            CompilerPassInputs::read(&self.root, &settings, &self.files(), open).unwrap()
        }

        fn inputs(&self) -> CompilerPassInputs {
            self.inputs_with(&AlConfig::default(), &HashMap::new())
        }

        fn save(&self) {
            save_in(&self.data, &self.inputs(), &vec!["finding".to_string()]).unwrap();
        }

        fn load(&self, inputs: &CompilerPassInputs) -> Option<Vec<String>> {
            load_in(&self.data, inputs)
        }
    }

    #[test]
    fn results_come_back_for_the_same_inputs() {
        let project = project();
        project.save();
        assert_eq!(
            project.load(&project.inputs()),
            Some(vec!["finding".to_string()])
        );
    }

    #[test]
    fn a_changed_file_drops_the_results() {
        let project = project();
        project.save();
        fs::write(
            project.root.join("src/B.Codeunit.al"),
            "codeunit 50101 B { var x: Integer; }",
        )
        .unwrap();
        assert_eq!(project.load(&project.inputs()), None);
    }

    #[test]
    fn a_file_with_the_same_size_and_time_but_other_text_drops_the_results() {
        let project = project();
        let path = project.root.join("src/B.Codeunit.al");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        project.save();
        fs::write(&path, "codeunit 50101 C { }").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(project.load(&project.inputs()), None);
    }

    #[test]
    fn a_deleted_file_drops_the_results() {
        let project = project();
        project.save();
        fs::remove_file(project.root.join("src/B.Codeunit.al")).unwrap();
        assert_eq!(project.load(&project.inputs()), None);
    }

    #[test]
    fn an_added_file_drops_the_results() {
        let project = project();
        project.save();
        fs::write(
            project.root.join("src/C.Codeunit.al"),
            "codeunit 50102 C { }",
        )
        .unwrap();
        let open = HashMap::from([(
            project.root.join("src/C.Codeunit.al"),
            "codeunit 50102 C { }".to_string(),
        )]);
        assert_eq!(
            project.load(&project.inputs_with(&AlConfig::default(), &open)),
            None
        );
    }

    #[test]
    fn an_unsaved_buffer_counts_as_the_file_text() {
        let project = project();
        project.save();
        let open = HashMap::from([(
            project.root.join("src/A.Codeunit.al"),
            "codeunit 50100 A { trigger OnRun() begin end; }".to_string(),
        )]);
        assert_eq!(
            project.load(&project.inputs_with(&AlConfig::default(), &open)),
            None
        );
    }

    #[test]
    fn changed_analyzer_settings_drop_the_results() {
        let project = project();
        project.save();
        let config = AlConfig {
            code_analyzers: vec!["CodeCop".to_string(), "UICop".to_string()],
            ..AlConfig::default()
        };
        assert_eq!(
            project.load(&project.inputs_with(&config, &HashMap::new())),
            None
        );

        let explicit_empty = AlConfig {
            code_analyzers_set: true,
            ..AlConfig::default()
        };
        assert_eq!(
            project.load(&project.inputs_with(&explicit_empty, &HashMap::new())),
            None
        );
    }

    #[test]
    fn a_changed_analyzer_dll_or_ruleset_drops_the_results() {
        let project = project();
        project.save();
        fs::write(
            &project.toolchain.analyzers.code_cop,
            "a newer analyzer build",
        )
        .unwrap();
        assert_eq!(project.load(&project.inputs()), None);

        project.save();
        fs::write(project.root.join("custom.ruleset.json"), r#"{"rules":[]}"#).unwrap();
        assert_eq!(project.load(&project.inputs()), None);
    }

    #[test]
    fn a_changed_dependency_drops_the_results() {
        let project = project();
        project.save();
        fs::write(project.packages.join("Base.app"), b"second build").unwrap();
        assert_eq!(project.load(&project.inputs()), None);

        project.save();
        fs::write(project.packages.join("Other.app"), b"added").unwrap();
        assert_eq!(project.load(&project.inputs()), None);

        project.save();
        fs::write(
            project.root.join("app.json"),
            r#"{"id":"1","name":"Sample","version":"2.0.0.0"}"#,
        )
        .unwrap();
        assert_eq!(project.load(&project.inputs()), None);
    }

    #[test]
    fn another_project_does_not_read_the_results() {
        let first = project();
        let second = project();
        first.save();
        // The same data directory, as when two roots hash to the same name.
        let entry = load_in::<Vec<String>>(&first.data, &second.inputs());
        assert_eq!(entry, None);
    }

    #[test]
    fn a_newer_schema_drops_the_results() {
        let project = project();
        project.save();
        let mut inputs = project.inputs();
        inputs.schema += 1;
        assert_eq!(project.load(&inputs), None);
    }
}
