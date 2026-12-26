//! The most recent complete, saved project compilation. A diagnostic in an
//! unchanged file can depend on any other file, so the unit of reuse is the
//! entire project. A miss only costs the normal background compilation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use al_project::{config::AlConfig, toolchain::AlToolchain};
use al_semantic::{AnalyzeProjectRequest, DiagnosticEntry};
use al_source::file_index::FileIndex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::source_cache::{create_private_dir, private_to_this_user};

const MAX_BYTES: u64 = 32 * 1024 * 1024;
const FILE: &str = "compiler-results.json";

/// A snapshot taken on the blocking pool. Only the digest and findings go to
/// disk, never the user's source, open buffers or raw configuration.
#[derive(PartialEq, Eq, Debug)]
pub struct CompilerResults {
    root: PathBuf,
    dir: PathBuf,
    digest: String,
    files: BTreeSet<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Stored<F, N> {
    digest: String,
    findings: F,
    native: N,
}

/// Compiler and native findings from a single input digest. The consumer
/// supplies the native diagnostic type so the workspace stays independent of
/// the query engine and of the LSP transport.
pub struct ProjectFindings<T> {
    pub compiler: Vec<DiagnosticEntry>,
    pub native: BTreeMap<PathBuf, Vec<T>>,
}

impl CompilerResults {
    /// A startup read can use the saved, complete project's fingerprint
    /// before the new index is built. Never use this path to write results.
    /// The next live pass still checks the index against the same disk inputs.
    pub fn read_before_index<T: serde::de::DeserializeOwned>(
        request: &AnalyzeProjectRequest,
        config: &AlConfig,
        toolchain: &AlToolchain,
        server_build: &str,
    ) -> Option<ProjectFindings<T>> {
        let dir = crate::project_data_dir(&request.project_root)?;
        // Cold starts have no prior report. Do not read the project twice.
        private_to_this_user(&dir, true).ok()?;
        private_to_this_user(&dir.join(FILE), false).ok()?;
        let (bridge, runtime) = al_semantic::find_bridge_dll().ok()?;
        Self::snapshot(
            request,
            config,
            toolchain,
            dir,
            &[bridge, runtime],
            server_build,
            None,
        )?
        .load_project()
    }

    /// The bridge scans all subdirectories, including files outside the
    /// editor's index. Use that same file set, and decline to persist or
    /// replay when any buffer would replace disk text.
    pub fn capture(
        request: &AnalyzeProjectRequest,
        config: &AlConfig,
        toolchain: &AlToolchain,
        server_build: &str,
        index: &FileIndex,
    ) -> Option<Self> {
        let dir = crate::project_data_dir(&request.project_root)?;
        let (bridge, runtime) = al_semantic::find_bridge_dll().ok()?;
        Self::snapshot(
            request,
            config,
            toolchain,
            dir,
            &[bridge, runtime],
            server_build,
            Some(index),
        )
    }

    fn snapshot(
        request: &AnalyzeProjectRequest,
        config: &AlConfig,
        toolchain: &AlToolchain,
        dir: PathBuf,
        bridge: &[PathBuf],
        server_build: &str,
        index: Option<&FileIndex>,
    ) -> Option<Self> {
        let root = &request.project_root;
        if !root.join("app.json").is_file() {
            return None;
        }
        let mut settings = serde_json::to_value(config).ok()?;
        settings.sort_all_objects();
        let mut hash = Sha256::new();
        hash.update(b"AL project diagnostics v4");
        hash.update(
            serde_json::to_vec(&(
                root,
                &request.package_cache,
                &request.analyzers,
                settings,
                config.code_analyzers_set,
                &toolchain.version,
                server_build,
                al_project::trust::inputs_fingerprint(root),
            ))
            .ok()?,
        );

        let mut inputs = BTreeSet::from([toolchain.alc.clone(), toolchain.code_analysis.clone()]);
        inputs.extend(bridge.iter().cloned());
        // The native pass also sees symbols from appLocalFolderPaths.
        // Use the project loader's folder selection and trust decisions.
        inputs.extend(
            al_project::project::configured_symbol_packages(root, config)
                .ok()?
                .packages,
        );
        inputs.extend(
            request
                .analyzers
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
        );
        if let Some(rules) = &config.rule_set_path {
            inputs.insert(root.join(rules));
        }
        if request.package_cache.try_exists().ok()? {
            for entry in fs::read_dir(&request.package_cache).ok()? {
                let path = entry.ok()?.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                {
                    inputs.insert(path);
                }
            }
        }
        let mut dirs = vec![root.clone()];
        let mut files = BTreeSet::new();
        while let Some(path) = dirs.pop() {
            for entry in fs::read_dir(path).ok()? {
                let entry = entry.ok()?;
                let kind = entry.file_type().ok()?;
                let path = entry.path();
                if kind.is_dir() {
                    dirs.push(path);
                } else if kind.is_symlink() {
                    // The compiler may follow directory links. Never read
                    // beyond the project or guess which trees it saw.
                    return None;
                } else if kind.is_file() {
                    let ext = path.extension().unwrap_or_default();
                    if ext.eq_ignore_ascii_case("al") {
                        files.insert(path);
                    } else if ext.eq_ignore_ascii_case("ruleset")
                        || ext.eq_ignore_ascii_case("json")
                        || entry.file_name() == ".editorconfig"
                    {
                        inputs.insert(path);
                    }
                }
            }
        }
        // Only replay native results when the compiler and the editor saw
        // exactly the same source set. A sibling app or an incomplete scan
        // can influence resolution even though the compiler never saw it.
        if index.is_some_and(|idx| !idx.is_complete() || idx.len() != files.len()) {
            return None;
        }
        let mut buffers: BTreeMap<_, _> = request
            .open_documents
            .iter()
            .map(|doc| (&doc.file, doc.source.as_bytes()))
            .collect();
        // A fast mtime/length stamp misses a checkout or package replacement
        // with preserved timestamps. Stream the contents into the digest.
        for path in files.iter().chain(&inputs) {
            let mut file = fs::File::open(path).ok()?;
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            hash.update(serde_json::to_vec(path).ok()?);
            hash.update(metadata.len().to_le_bytes());
            let buffer = buffers.remove(path);
            let indexed = index.filter(|_| files.contains(path));
            if buffer.is_some() || indexed.is_some() {
                let mut bytes = Vec::new();
                let limit = al_source::file_index::MAX_AL_FILE_BYTES;
                file.take(limit + 1).read_to_end(&mut bytes).ok()?;
                if bytes.len() as u64 > limit || bytes.len() as u64 != metadata.len() {
                    return None;
                }
                let matches = |text: &[u8]| {
                    bytes == text || bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) == Some(text)
                };
                if buffer.is_some_and(|text| !matches(text)) {
                    return None;
                }
                if let Some(index) = indexed {
                    if !matches(index.files.get(path)?.as_bytes()) {
                        return None;
                    }
                }
                hash.update(&bytes);
            } else if io::copy(&mut file, &mut hash).ok()? != metadata.len() {
                return None;
            }
        }
        if !buffers.is_empty() {
            return None;
        }
        Some(Self {
            root: root.clone(),
            dir,
            digest: format!("{:x}", hash.finalize()),
            files,
        })
    }

    /// Accept only a private, complete entry for precisely these inputs.
    /// Paths from a cache file cannot install diagnostics on unrelated URIs.
    pub fn load_project<T: serde::de::DeserializeOwned>(&self) -> Option<ProjectFindings<T>> {
        private_to_this_user(&self.dir, true).ok()?;
        let path = self.dir.join(FILE);
        private_to_this_user(&path, false).ok()?;
        let file = fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let stored: Stored<Vec<DiagnosticEntry>, BTreeMap<PathBuf, Vec<T>>> =
            serde_json::from_slice(&bytes).ok()?;
        if stored.digest != self.digest
            || stored.native.keys().any(|path| !self.files.contains(path))
            || stored
                .findings
                .iter()
                .any(|entry| !self.files.contains(&entry.file))
        {
            return None;
        }
        Some(ProjectFindings {
            compiler: stored.findings,
            native: stored.native,
        })
    }

    /// Replace the previous complete result atomically. No failed or
    /// cancelled compilation is passed to this method.
    pub fn save_project<T: Serialize>(
        &self,
        findings: &[DiagnosticEntry],
        native: &BTreeMap<PathBuf, Vec<T>>,
    ) -> io::Result<()> {
        if native.keys().any(|path| !self.files.contains(path)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "native findings include files outside the project snapshot",
            ));
        }
        create_private_dir(&self.dir)?;
        private_to_this_user(&self.dir, true)
            .map_err(|reason| io::Error::new(io::ErrorKind::PermissionDenied, reason))?;
        let marker = self.dir.join(crate::test_results::PROJECT_ROOT_MARKER);
        if !marker.try_exists()? {
            let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
            file.write_all(self.root.to_string_lossy().as_bytes())?;
            if let Err(error) = file.persist_noclobber(marker) {
                if error.error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error.error);
                }
            }
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        let stored = Stored {
            digest: self.digest.clone(),
            native,
            findings: findings
                .iter()
                .filter(|entry| self.files.contains(&entry.file))
                .collect::<Vec<_>>(),
        };
        let bytes = serde_json::to_vec(&stored)?;
        if bytes.len() as u64 <= MAX_BYTES {
            tmp.write_all(&bytes)?;
            tmp.persist(self.dir.join(FILE))
                .map_err(|error| error.error)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl CompilerResults {
        fn save(&self, findings: &[DiagnosticEntry]) -> io::Result<()> {
            self.save_project::<()>(findings, &BTreeMap::new())
        }
        fn load(&self) -> Option<Vec<DiagnosticEntry>> {
            Some(self.load_project::<()>()?.compiler)
        }
    }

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
        fn request(&self) -> AnalyzeProjectRequest {
            AnalyzeProjectRequest {
                project_root: self.root.clone(),
                package_cache: self.packages.clone(),
                analyzers: vec![self
                    .toolchain
                    .analyzers
                    .code_cop
                    .to_string_lossy()
                    .into_owned()],
                open_documents: Vec::new(),
            }
        }

        fn capture(&self, request: &AnalyzeProjectRequest) -> Option<CompilerResults> {
            CompilerResults::snapshot(
                request,
                &AlConfig::default(),
                &self.toolchain,
                self.data.clone(),
                &[],
                "test-build",
                None,
            )
        }

        fn saved(&self) -> CompilerResults {
            self.capture(&self.request()).unwrap()
        }

        fn finding(&self) -> DiagnosticEntry {
            DiagnosticEntry {
                file: self.root.join("src/A.Codeunit.al"),
                line: 2,
                column: 3,
                end_line: 2,
                end_column: 4,
                severity: "error".into(),
                code: "AL0118".into(),
                message: "test finding".into(),
            }
        }
    }

    #[test]
    fn a_changed_package_in_an_additional_symbol_folder_invalidates_saved_diagnostics() {
        let app = project();
        let config = AlConfig {
            app_local_folder_paths: vec![PathBuf::from("additional")],
            ..AlConfig::default()
        };
        let capture = || {
            CompilerResults::snapshot(
                &app.request(),
                &config,
                &app.toolchain,
                app.data.clone(),
                &[],
                "test-build",
                None,
            )
            .unwrap()
        };
        let folder = app.root.join("additional");
        let package = folder.join("Symbols.app");
        let no_symbols = capture();
        fs::create_dir(&folder).unwrap();
        fs::write(&package, b"first").unwrap();
        let saved = capture();
        assert_ne!(no_symbols, saved);
        let original_time = fs::metadata(&package).unwrap().modified().unwrap();
        fs::write(&package, b"other").unwrap();
        fs::File::open(&package)
            .unwrap()
            .set_modified(original_time)
            .unwrap();
        assert_ne!(saved, capture());
        fs::remove_file(&package).unwrap();
        assert_eq!(no_symbols, capture());
    }

    #[test]
    fn only_the_last_complete_compilation_is_kept() {
        let app = project();
        let snapshot = app.saved();
        assert!(snapshot.load().is_none());
        snapshot.save(&[app.finding()]).unwrap();
        assert_eq!(app.saved().load().unwrap()[0].code, "AL0118");
        let stored = fs::read_to_string(app.data.join(FILE)).unwrap();
        assert!(!stored.contains("codeunit 50100"));
        snapshot.save(&[]).unwrap();
        assert!(app.saved().load().unwrap().is_empty());
        assert_eq!(
            fs::read_dir(&app.data).unwrap().count(),
            2,
            "marker and result"
        );
    }

    #[test]
    fn replacing_any_input_with_same_size_and_mtime_invalidates_the_whole_project() {
        let app = project();
        for path in [
            app.root.join("src/B.Codeunit.al"),
            app.root.join("app.json"),
            app.packages.join("Base.app"),
            app.toolchain.code_analysis.clone(),
            app.toolchain.analyzers.code_cop.clone(),
        ] {
            app.saved().save(&[app.finding()]).unwrap();
            let saved_time = fs::metadata(&path).unwrap().modified().unwrap();
            let mut data = fs::read(&path).unwrap();
            data[0] ^= 1;
            fs::write(&path, data).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(saved_time)
                .unwrap();
            assert!(app.saved().load().is_none(), "{}", path.display());
        }
    }

    #[test]
    fn tracks_deletions_additions_nested_files_and_rulesets() {
        let app = project();
        let original = app.saved();
        for name in [
            "src/.hidden.al",
            "src/C.Table.AL",
            "project.ruleset",
            "src/more.json",
        ] {
            fs::write(app.root.join(name), b"added").unwrap();
            assert_ne!(original, app.saved(), "{name}");
            fs::remove_file(app.root.join(name)).unwrap();
            assert_eq!(original, app.saved());
        }
        fs::remove_file(app.root.join("src/B.Codeunit.al")).unwrap();
        assert_ne!(original, app.saved());
    }

    #[test]
    fn matching_open_file_reuses_results_but_unsaved_and_new_buffers_do_not() {
        let app = project();
        let mut request = app.request();
        request.open_documents.push(al_semantic::OpenDocument {
            file: app.root.join("src/A.Codeunit.al"),
            source: std::sync::Arc::new("codeunit 50100 A { }".into()),
        });
        assert_eq!(app.saved(), app.capture(&request).unwrap());
        request.open_documents[0].source = std::sync::Arc::new("codeunit 50100 B { }".into());
        assert!(app.capture(&request).is_none());
        request.open_documents[0].file = app.root.join("new.al");
        assert!(app.capture(&request).is_none());
    }

    #[test]
    fn changed_settings_toolchain_or_analyzer_list_force_a_fresh_pass() {
        let mut app = project();
        let original = app.saved();
        let mut request = app.request();
        request.analyzers.clear();
        assert_ne!(original, app.capture(&request).unwrap());
        let mut config = AlConfig::default();
        config.background_code_analysis = !config.background_code_analysis;
        assert_ne!(
            original,
            CompilerResults::snapshot(
                &app.request(),
                &config,
                &app.toolchain,
                app.data.clone(),
                &[],
                "test-build",
                None,
            )
            .unwrap()
        );
        app.toolchain.version.push_str(".new");
        assert_ne!(original, app.saved());
    }

    #[test]
    fn an_incomplete_or_outdated_native_index_is_not_replayed() {
        let app = project();
        let index = FileIndex::new();
        let snapshot = || {
            CompilerResults::snapshot(
                &app.request(),
                &AlConfig::default(),
                &app.toolchain,
                app.data.clone(),
                &[],
                "test-build",
                Some(&index),
            )
        };
        assert!(snapshot().is_none());
        index.scan(&app.root).unwrap();
        assert!(snapshot().is_some());
        index.add_file(app.finding().file, "codeunit 61000 Outdated {}".into());
        assert!(snapshot().is_none());
        index.scan(&app.root).unwrap();
        index.add_file(
            app.root.join("../Another.al"),
            "codeunit 61000 Elsewhere {}".into(),
        );
        assert!(snapshot().is_none());
    }

    #[test]
    fn native_and_compiler_reports_share_inputs_and_the_server_build() {
        let app = project();
        let entry = app.saved();
        let native = BTreeMap::from([(app.finding().file, vec!["AL-NL002"])]);
        entry.save_project(&[app.finding()], &native).unwrap();
        let saved = app.saved().load_project::<String>().unwrap();
        assert_eq!(saved.compiler[0].code, "AL0118");
        assert_eq!(saved.native[&app.finding().file], ["AL-NL002"]);
        let updated = CompilerResults::snapshot(
            &app.request(),
            &AlConfig::default(),
            &app.toolchain,
            app.data.clone(),
            &[],
            "new-build",
            None,
        )
        .unwrap();
        assert!(updated.load_project::<String>().is_none());
        let foreign = BTreeMap::from([(app.root.join("../Other.al"), vec!["AL-NL002"])]);
        assert!(entry.save_project(&[], &foreign).is_err());
        let forged = Stored {
            digest: entry.digest.clone(),
            findings: Vec::<DiagnosticEntry>::new(),
            native: foreign,
        };
        fs::write(app.data.join(FILE), serde_json::to_vec(&forged).unwrap()).unwrap();
        assert!(entry.load_project::<String>().is_none());
    }

    #[test]
    fn corrupt_oversized_and_foreign_entries_are_cache_misses() {
        let app = project();
        let entry = app.saved();
        entry.save(&[]).unwrap();
        let path = app.data.join(FILE);
        fs::write(&path, "{").unwrap();
        assert!(entry.load().is_none());
        let mut finding = app.finding();
        finding.file = app.root.join("../Other.al");
        let forged = Stored {
            digest: entry.digest.clone(),
            findings: vec![finding],
            native: BTreeMap::<PathBuf, Vec<()>>::new(),
        };
        fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();
        assert!(entry.load().is_none());
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(entry.load().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn skips_untrusted_cache_permissions_and_linked_paths() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let app = project();
        let entry = app.saved();
        entry.save(&[app.finding()]).unwrap();
        let path = app.data.join(FILE);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(entry.load().is_none());
        let moved = app.data.join("other");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(entry.load().is_none());
        symlink(&app.root, app.root.join("src/loop")).unwrap();
        assert!(app.capture(&app.request()).is_none());
    }
}
