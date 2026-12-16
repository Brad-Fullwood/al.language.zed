//! Workspace configuration.
//!
//! Settings follow Microsoft AL extension naming where applicable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigLoadError {
    #[error("Cannot inspect AL settings '{}': {source}", path.display())]
    Inspect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Cannot read AL settings '{}': {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "AL settings '{}' is {bytes} bytes; maximum accepted size is {cap} bytes",
        path.display()
    )]
    TooLarge { path: PathBuf, bytes: u64, cap: u64 },
    #[error("Invalid AL settings JSON in '{}': {message}", path.display())]
    InvalidJson { path: PathBuf, message: String },
    #[error("Invalid AL settings in '{}': {message}", path.display())]
    InvalidSettings { path: PathBuf, message: String },
}

impl ConfigLoadError {
    /// The settings file the error is about.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Inspect { path, .. }
            | Self::Read { path, .. }
            | Self::TooLarge { path, .. }
            | Self::InvalidJson { path, .. }
            | Self::InvalidSettings { path, .. } => path,
        }
    }

    /// What is wrong with [`Self::path`], worded to follow the file name.
    ///
    /// A message that names the file itself, for example relative to the
    /// project, uses this in place of the whole error, whose absolute path
    /// can push the reason past a display cap.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Inspect { source, .. } => format!("cannot be inspected: {source}"),
            Self::Read { source, .. } => format!("cannot be read: {source}"),
            Self::TooLarge { bytes, cap, .. } => {
                format!("is {bytes} bytes, and at most {cap} bytes are accepted")
            }
            Self::InvalidJson { message, .. } => format!("is not valid JSON: {message}"),
            Self::InvalidSettings { message, .. } => format!("holds invalid settings: {message}"),
        }
    }
}

/// Merged configuration for an AL workspace.
///
/// Settings can be updated at runtime via `workspace/didChangeConfiguration`.
///
/// See `Docs/reference/settings.md` for the full MS→Zed setting mapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AlConfig {
    /// Enable semantic code analysis via .NET bridge.
    pub enable_code_analysis: bool,

    pub background_code_analysis: bool,

    /// Scope for diagnostics: `project` or `openFiles`.
    pub diagnostics_scope: DiagnosticsScope,

    /// When to run diagnostics: `continuous` or `onSave`.
    pub diagnostics_trigger: DiagnosticsTrigger,

    /// The analyzers `al.codeAnalyzers` lists (e.g., "CodeCop", "AppSourceCop",
    /// "UICop", "PerTenantCop"). Read the list to run through
    /// [`AlConfig::effective_code_analyzers`], which also covers the unset case.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub code_analyzers: Vec<String>,

    /// True when `al.codeAnalyzers` was present, so an empty list means "run
    /// no analyzers" rather than "unset". Set by `merge` only and not
    /// persisted.
    #[serde(skip)]
    pub code_analyzers_set: bool,

    // These settings are forwarded to the official alc backend.
    /// Enable external rulesets (local .ruleset.json files).
    pub enable_external_rulesets: bool,

    /// Path to a ruleset file for custom diagnostic severity overrides.
    pub rule_set_path: Option<PathBuf>,

    /// Additional assembly probing paths for CodeAnalysis DLLs.
    pub assembly_probing_paths: Vec<PathBuf>,

    /// Output analyzer performance statistics in diagnostics.
    pub output_analyzer_statistics: bool,

    /// Enable code actions (quick fixes, refactorings).
    pub enable_code_actions: bool,

    /// Formatter options applied by the native LSP formatter. These mirror
    /// `.alformat.json` so editor settings and command-line formatting have
    /// the same advanced controls.
    pub formatting: FormattingConfig,

    pub inlay_hints: InlayHintConfig,

    /// Enables native lint diagnostics.
    pub enable_native_lint: bool,

    /// Per-rule enable/disable overrides. Key is rule code (e.g. "AL-NL001").
    /// Only takes effect when `enable_native_lint` is `true`.
    pub native_lint_rules: HashMap<String, bool>,

    /// Custom package cache path. If None, uses `<project>/.alpackages/`.
    pub package_cache_path: Option<PathBuf>,

    /// Additional local .app paths for symbol indexing.
    pub app_local_folder_paths: Vec<PathBuf>,

    /// Custom NuGet feeds for symbol package download.
    pub nuget_feeds: Vec<NuGetFeedConfig>,

    /// Country/region for localized BC symbol packages.
    pub symbols_country_region: Option<String>,

    /// Use only custom feeds (disable built-in `dynamicssmb2` feed).
    pub use_only_custom_feeds: bool,

    /// Let the Run Test code lens execute a test that needs Business Central
    /// on the server of the launch configuration.
    pub run_live_tests: bool,

    /// Additional compilation options passed to alc.
    pub compilation_options: Vec<String>,

    pub incremental_build: bool,

    /// Build backend choice. `None` (unset) picks Microsoft's `alc` when the
    /// toolchain is found and the native emitter otherwise. `Some(true)` forces
    /// `alc` (an error when no toolchain is found), `Some(false)` forces native.
    pub use_official_compiler: Option<bool>,

    /// Optional per-document size cap in bytes.
    pub max_document_size_bytes: Option<usize>,

    /// Threads for index building. `None` uses half the cores, between 2 and 4.
    pub index_threads: Option<usize>,
}

/// Outcome of merging one batch of settings.
///
/// The two lists are kept apart because they call for different handling: a
/// `.vscode/settings.json` is shared with Microsoft's AL extension, whose
/// `al.*` keys this crate does not model, so an unknown key is normal and only
/// worth a warning, while a modeled key holding the wrong kind of value is a
/// mistake the user has to see.
#[derive(Debug, Clone, Default)]
pub struct SettingsMergeReport {
    /// Keys that are not modeled here. Skipped and reported.
    pub unknown_keys: Vec<String>,
    /// Modeled keys whose value has the wrong shape. Skipped and reported.
    pub invalid_values: Vec<String>,
    /// The batch itself could not be read, so nothing in it was applied.
    pub root_error: Option<String>,
}

impl SettingsMergeReport {
    pub fn is_empty(&self) -> bool {
        self.unknown_keys.is_empty() && self.invalid_values.is_empty() && self.root_error.is_none()
    }

    /// Every issue, the unreadable root first, then invalid values.
    pub fn into_issues(self) -> Vec<String> {
        let mut issues: Vec<String> = self.root_error.into_iter().collect();
        issues.extend(self.invalid_values);
        issues.extend(self.unknown_keys);
        issues
    }
}

/// NuGet feed configuration for symbol download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NuGetFeedConfig {
    /// Feed name (display only).
    pub name: String,
    /// Feed URL (index endpoint).
    pub url: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticsScope {
    #[default]
    Project,
    /// Only lint files currently open in the editor.
    OpenFiles,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticsTrigger {
    #[default]
    Continuous,
    OnSave,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InlayHintConfig {
    /// Show parameter name hints in procedure calls.
    pub parameter_names: bool,

    /// Show return type hints on procedures without explicit return type.
    pub return_types: bool,
}

/// Advanced native formatter settings. Defaults are strict no-ops so the
/// usual LSP `tabSize` and `insertSpaces` options remain authoritative for
/// indentation unless a client explicitly supplies them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FormattingConfig {
    /// `preserve`, `one`, or `two` blank lines between procedures.
    pub blank_lines_between_procedures: BlankLinesBetweenProcedures,
    /// Maximum property line length; zero disables wrapping.
    pub max_line_length: usize,
    /// `sameLine` or `nextLine` brace placement.
    pub brace_style: BraceStyle,
    /// Sort contiguous object-level property runs alphabetically.
    pub sort_properties: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlankLinesBetweenProcedures {
    #[default]
    Preserve,
    One,
    Two,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BraceStyle {
    SameLine,
    #[default]
    NextLine,
}

impl Default for AlConfig {
    fn default() -> Self {
        Self {
            enable_code_analysis: true,
            background_code_analysis: true,
            diagnostics_scope: DiagnosticsScope::default(),
            diagnostics_trigger: DiagnosticsTrigger::default(),
            code_analyzers: Vec::new(),
            code_analyzers_set: false,
            enable_external_rulesets: false,
            rule_set_path: None,
            assembly_probing_paths: Vec::new(),
            output_analyzer_statistics: false,
            enable_code_actions: true,
            formatting: FormattingConfig::default(),
            inlay_hints: InlayHintConfig::default(),
            enable_native_lint: true,
            native_lint_rules: HashMap::new(),
            package_cache_path: None,
            app_local_folder_paths: Vec::new(),
            nuget_feeds: Vec::new(),
            symbols_country_region: None,
            use_only_custom_feeds: false,
            run_live_tests: false,
            compilation_options: Vec::new(),
            incremental_build: false,
            use_official_compiler: None,
            max_document_size_bytes: None,
            index_threads: None,
        }
    }
}

impl Default for InlayHintConfig {
    fn default() -> Self {
        Self {
            parameter_names: true,
            return_types: false,
        }
    }
}

impl AlConfig {
    /// The analyzers to run for the project at `project_root`: the
    /// `al.codeAnalyzers` list when the setting is present (an empty list runs
    /// none), otherwise the default for the project's target.
    #[must_use]
    pub fn effective_code_analyzers(&self, project_root: &std::path::Path) -> Vec<String> {
        if self.code_analyzers_set || !self.code_analyzers.is_empty() {
            self.code_analyzers.clone()
        } else {
            crate::analyzers::default_code_analyzers(project_root)
        }
    }
}

impl AlConfig {
    /// Return true if the given native lint rule code should run.
    ///
    /// Returns false when `enable_native_lint` is false (master toggle off).
    /// Otherwise checks `native_lint_rules` for an explicit override; defaults to true.
    pub fn is_lint_rule_enabled(&self, code: &str) -> bool {
        if !self.enable_native_lint {
            return false;
        }
        *self.native_lint_rules.get(code).unwrap_or(&true)
    }

    /// Default path for persisted settings: `~/.config/al-lsp/settings.json`.
    ///
    /// On Windows, when neither `XDG_CONFIG_HOME` nor `HOME` is set, the path is
    /// under `%APPDATA%`. Returns `None` if no base directory can be determined.
    pub fn default_settings_path() -> Option<PathBuf> {
        // Honour XDG_CONFIG_HOME if set, otherwise fall back to ~/.config.
        let config_dir = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .or_else(|| {
                if cfg!(target_os = "windows") {
                    std::env::var_os("APPDATA")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                } else {
                    None
                }
            })?;
        Some(config_dir.join("al-lsp").join("settings.json"))
    }

    /// Persist the current config to disk as JSON.
    ///
    /// Writes atomically via a temp file + rename to prevent partial-write
    /// corruption if the process is killed mid-write. Creates parent
    /// directories as needed.
    pub fn persist(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        // Write to a uniquely-named sibling temp file, then rename atomically.
        // Using pid + a counter avoids collisions when multiple processes write
        // concurrently, and avoids clobbering an existing .tmp file that may be
        // another in-flight write.
        use std::sync::atomic::{AtomicU64, Ordering};
        static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("settings"),
            std::process::id(),
            seq,
        );
        // Require a parent directory so the temp file is a sibling of the
        // target and the rename is atomic on the same filesystem. Falling back
        // to a cwd-relative temp file would break atomicity (cwd is unstable in
        // a daemon) and could rename across filesystems.
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "config path has no parent directory",
            )
        })?;
        let tmp_path = parent.join(&tmp_name);
        std::fs::write(&tmp_path, &json)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Load config from a persisted JSON file.
    ///
    /// A missing file is valid absence. Existing unreadable, oversized,
    /// malformed, or invalid settings files are errors and never fall back to
    /// defaults.
    pub fn load(path: &Path) -> Result<Option<Self>, ConfigLoadError> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ConfigLoadError::Inspect {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        if !metadata.is_file() {
            return Err(ConfigLoadError::InvalidSettings {
                path: path.to_path_buf(),
                message: "path is not a regular file".to_string(),
            });
        }
        if metadata.len() > MAX_EDITOR_SETTINGS_BYTES {
            return Err(ConfigLoadError::TooLarge {
                path: path.to_path_buf(),
                bytes: metadata.len(),
                cap: MAX_EDITOR_SETTINGS_BYTES,
            });
        }
        let data = std::fs::read_to_string(path).map_err(|source| ConfigLoadError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let value: serde_json::Value = serde_json::from_str(crate::project::strip_utf8_bom(&data))
            .map_err(|error| ConfigLoadError::InvalidJson {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        if !value.is_object() {
            return Err(ConfigLoadError::InvalidSettings {
                path: path.to_path_buf(),
                message: "settings file must contain a JSON object".to_string(),
            });
        }

        let mut cfg = AlConfig::default();
        let issues = cfg.merge(&value);
        if !issues.is_empty() {
            return Err(ConfigLoadError::InvalidSettings {
                path: path.to_path_buf(),
                message: issues.join(", "),
            });
        }
        Ok(Some(cfg))
    }

    /// Load the effective non-LSP configuration for a project.
    ///
    /// CLI, daemon, and DAP processes do not receive
    /// `workspace/didChangeConfiguration`, so they merge the persisted
    /// al-lsp settings first, then project-local VS Code and Zed settings.
    /// Project settings win. This keeps build backend, analyzer, and package
    /// folder selection aligned with the editor instead of silently reverting
    /// to defaults outside the LSP process.
    ///
    /// Settings that ship in the repository and can run code, load an assembly
    /// or choose a package feed apply only when the project root is trusted;
    /// see [`crate::trust`]. Callers that want to tell the user what was
    /// ignored use [`crate::trust::evaluate`] instead, which returns the same
    /// configuration with the decision beside it.
    pub fn load_effective(project_root: &Path) -> Result<Self, ConfigLoadError> {
        Ok(crate::trust::evaluate(project_root)?.config)
    }

    /// Merge AL settings from an editor-shaped value.
    ///
    /// Accepted inputs include a full Zed settings object
    /// (`lsp.al-lsp.settings`), flat VS Code keys (`al.foo`), the LSP
    /// `{ "al": { ... } }` envelope, and already-normalized server keys.
    /// Extension-only launch settings are intentionally filtered out.
    ///
    /// Returns only the invalid values. `al.*` keys this crate does not model
    /// are logged and skipped: the same file configures Microsoft's AL
    /// extension, which has many more of them.
    pub fn merge_editor_settings(&mut self, value: &serde_json::Value) -> Vec<String> {
        let report = self.merge_editor_settings_reporting(value);
        if !report.unknown_keys.is_empty() || !report.invalid_values.is_empty() {
            tracing::warn!(
                unknown = ?report.unknown_keys,
                invalid = ?report.invalid_values,
                "ignoring AL settings this server does not model"
            );
        }
        report.root_error.into_iter().collect()
    }

    /// [`merge_editor_settings`] with the unknown keys returned rather than
    /// logged, for callers that surface them in the editor.
    ///
    /// [`merge_editor_settings`]: Self::merge_editor_settings
    pub fn merge_editor_settings_reporting(
        &mut self,
        value: &serde_json::Value,
    ) -> SettingsMergeReport {
        let nested = value
            .pointer("/lsp/al-lsp/settings")
            .or_else(|| value.get("settings"));
        let (value, accept_normalized_keys) = match nested {
            Some(settings) => (settings, true),
            None => (value, false),
        };
        let mut normalized = serde_json::Map::new();
        let Some(settings) = value.as_object() else {
            return SettingsMergeReport {
                root_error: Some("settings root must be an object".to_string()),
                ..SettingsMergeReport::default()
            };
        };

        for (key, value) in settings {
            if key == "al" {
                if let Some(children) = value.as_object() {
                    for (child_key, child_value) in children {
                        insert_editor_setting(&mut normalized, child_key, child_value);
                    }
                }
                continue;
            }
            if accept_normalized_keys || key.starts_with("al.") || is_al_setting_key(key) {
                insert_editor_setting(&mut normalized, key, value);
            }
        }
        self.merge_reporting(&serde_json::Value::Object(normalized))
    }

    /// Parse and merge serialized editor settings passed across a process
    /// boundary (currently the Zed extension → native DAP launch path).
    pub fn merge_editor_settings_json(&mut self, source: &str) -> Result<Vec<String>, String> {
        if source.len() as u64 > MAX_EDITOR_SETTINGS_BYTES {
            return Err(format!(
                "serialized AL settings are {} bytes; cap is {MAX_EDITOR_SETTINGS_BYTES}",
                source.len()
            ));
        }
        let value: serde_json::Value = serde_json::from_str(source)
            .map_err(|error| format!("invalid serialized AL settings: {error}"))?;
        if !value.is_object() {
            return Err("serialized AL settings must be a JSON object".to_string());
        }
        Ok(self.merge_editor_settings(&value))
    }

    /// Merge new settings into this config. Only fields present in
    /// the incoming JSON are updated; absent fields keep their current value.
    ///
    /// Strict: nothing is applied when the batch carries any issue, and every
    /// issue is returned. Used for this project's own persisted settings file.
    /// Settings that come from an editor go through [`merge_reporting`] or
    /// [`merge_editor_settings`], which keep the keys they understand.
    ///
    /// [`merge_reporting`]: Self::merge_reporting
    /// [`merge_editor_settings`]: Self::merge_editor_settings
    pub fn merge(&mut self, settings: &serde_json::Value) -> Vec<String> {
        let mut candidate = self.clone();
        let report = candidate.merge_in_place(settings);
        if report.is_empty() {
            *self = candidate;
        }
        report.into_issues()
    }

    /// Merge per key, reporting rather than rejecting.
    ///
    /// Every key that is modeled here and carries a value of the right shape
    /// is applied. A key this crate does not model, and a modeled key whose
    /// value has the wrong shape, are skipped and reported. Used for settings
    /// that come from an editor, where both cases are normal: the same file
    /// configures Microsoft's AL extension, which models more `al.*` keys and
    /// gives some of the shared ones a different type.
    pub fn merge_reporting(&mut self, settings: &serde_json::Value) -> SettingsMergeReport {
        self.merge_in_place(settings)
    }

    fn merge_in_place(&mut self, settings: &serde_json::Value) -> SettingsMergeReport {
        let mut report = SettingsMergeReport::default();

        let obj = match settings.as_object() {
            Some(o) => o,
            None => {
                report.root_error = Some("settings root must be an object".to_string());
                return report;
            }
        };
        let shape_issues = validate_setting_shapes(obj);
        let invalid_keys: std::collections::HashSet<&str> =
            shape_issues.iter().map(|(key, _)| key.as_str()).collect();
        report
            .invalid_values
            .extend(shape_issues.iter().map(|(_, message)| message.clone()));

        for key in obj.keys() {
            // A key whose value has the wrong shape is skipped whole rather
            // than half-applied: `merge_string_array` and friends would
            // otherwise keep the entries they could read.
            if invalid_keys.contains(key.as_str()) {
                continue;
            }
            match key.as_str() {
                "enableCodeAnalysis" => merge_bool(obj, key, &mut self.enable_code_analysis),
                "backgroundCodeAnalysis" => {
                    merge_bool(obj, key, &mut self.background_code_analysis)
                }
                "diagnosticsScope" => {
                    if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                        match serde_json::from_value::<DiagnosticsScope>(serde_json::Value::String(
                            s.to_string(),
                        )) {
                            Ok(scope) => self.diagnostics_scope = scope,
                            Err(_) => report
                                .invalid_values
                                .push(format!("diagnosticsScope={s:?}")),
                        }
                    }
                }
                "diagnosticsTrigger" => {
                    if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                        match serde_json::from_value::<DiagnosticsTrigger>(
                            serde_json::Value::String(s.to_string()),
                        ) {
                            Ok(trigger) => self.diagnostics_trigger = trigger,
                            Err(_) => report
                                .invalid_values
                                .push(format!("diagnosticsTrigger={s:?}")),
                        }
                    }
                }
                "codeAnalyzers" => {
                    merge_string_array(obj, key, &mut self.code_analyzers);
                    if obj.get(key).is_some_and(|v| v.is_array()) {
                        self.code_analyzers_set = true;
                    }
                }
                "enableExternalRulesets" => {
                    merge_bool(obj, key, &mut self.enable_external_rulesets)
                }
                "ruleSetPath" => merge_optional_path(obj, key, &mut self.rule_set_path),
                "assemblyProbingPaths" => {
                    merge_path_array(obj, key, &mut self.assembly_probing_paths)
                }
                "outputAnalyzerStatistics" => {
                    merge_bool(obj, key, &mut self.output_analyzer_statistics)
                }
                "enableCodeActions" => merge_bool(obj, key, &mut self.enable_code_actions),
                "formatting" => {
                    let Some(formatting) = obj.get(key).and_then(|value| value.as_object()) else {
                        report.invalid_values.push("formatting".to_string());
                        continue;
                    };
                    for (format_key, value) in formatting {
                        match format_key.as_str() {
                            "blankLinesBetweenProcedures" => match serde_json::from_value::<
                                BlankLinesBetweenProcedures,
                            >(
                                value.clone()
                            ) {
                                Ok(value) => self.formatting.blank_lines_between_procedures = value,
                                Err(_) => report.invalid_values.push(format!(
                                    "formatting.blankLinesBetweenProcedures={value}"
                                )),
                            },
                            "maxLineLength" => {
                                match value.as_u64().and_then(|value| usize::try_from(value).ok()) {
                                    Some(value) => self.formatting.max_line_length = value,
                                    None => report
                                        .invalid_values
                                        .push(format!("formatting.maxLineLength={value}")),
                                }
                            }
                            "braceStyle" => {
                                match serde_json::from_value::<BraceStyle>(value.clone()) {
                                    Ok(value) => self.formatting.brace_style = value,
                                    Err(_) => report
                                        .invalid_values
                                        .push(format!("formatting.braceStyle={value}")),
                                }
                            }
                            "sortProperties" => match value.as_bool() {
                                Some(value) => self.formatting.sort_properties = value,
                                None => report
                                    .invalid_values
                                    .push(format!("formatting.sortProperties={value}")),
                            },
                            _ => report.unknown_keys.push(format!("formatting.{format_key}")),
                        }
                    }
                }
                "inlayHints" => {
                    if let Some(hints) = obj.get(key) {
                        if let Some(v) = hints.get("parameterNames").and_then(|v| v.as_bool()) {
                            self.inlay_hints.parameter_names = v;
                        }
                        if let Some(v) = hints.get("returnTypes").and_then(|v| v.as_bool()) {
                            self.inlay_hints.return_types = v;
                        }
                    }
                }
                "enableNativeLint" => merge_bool(obj, key, &mut self.enable_native_lint),
                "nativeLintRules" => {
                    if let Some(map) = obj.get(key).and_then(|v| v.as_object()) {
                        for (rule, val) in map {
                            if let Some(enabled) = val.as_bool() {
                                self.native_lint_rules.insert(rule.clone(), enabled);
                            }
                        }
                    }
                }
                "packageCachePath" => merge_optional_path(obj, key, &mut self.package_cache_path),
                "appLocalFolderPaths" => {
                    merge_path_array(obj, key, &mut self.app_local_folder_paths)
                }
                "nugetFeeds" => {
                    if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
                        let mut accepted: Vec<NuGetFeedConfig> = Vec::with_capacity(arr.len());
                        let mut rejected = false;
                        for (i, v) in arr.iter().enumerate() {
                            match serde_json::from_value::<NuGetFeedConfig>(v.clone()) {
                                Ok(f) => accepted.push(f),
                                Err(_) => {
                                    report.invalid_values.push(format!("nugetFeeds[{i}]"));
                                    rejected = true;
                                }
                            }
                        }
                        if !rejected {
                            self.nuget_feeds = accepted;
                        }
                    }
                }
                "symbolsCountryRegion" => {
                    merge_optional_string(obj, key, &mut self.symbols_country_region)
                }
                "useOnlyCustomFeeds" => merge_bool(obj, key, &mut self.use_only_custom_feeds),
                "runLiveTests" => merge_bool(obj, key, &mut self.run_live_tests),
                "compilationOptions" => merge_string_array(obj, key, &mut self.compilation_options),
                "incrementalBuild" => merge_bool(obj, key, &mut self.incremental_build),
                "useOfficialCompiler" => match obj.get(key) {
                    Some(serde_json::Value::Null) => self.use_official_compiler = None,
                    Some(v) => {
                        if let Some(b) = v.as_bool() {
                            self.use_official_compiler = Some(b);
                        }
                    }
                    None => {}
                },
                "maxDocumentSizeBytes" => match obj.get(key) {
                    Some(serde_json::Value::Null) => self.max_document_size_bytes = None,
                    Some(v) => match v.as_u64() {
                        Some(n) => self.max_document_size_bytes = Some(n as usize),
                        // A non-integer / negative value is a typo; surface it
                        // rather than silently retaining the current value.
                        None => report
                            .invalid_values
                            .push(format!("maxDocumentSizeBytes={v}")),
                    },
                    None => {}
                },
                "indexThreads" => match obj.get(key) {
                    Some(serde_json::Value::Null) => self.index_threads = None,
                    Some(v) => match v.as_u64().filter(|n| *n >= 1) {
                        // `al_symbols::index_pool::MAX_INDEX_THREADS` is 64. The
                        // pool clamps again, this keeps the stored value sane.
                        Some(n) => self.index_threads = Some(n.min(MAX_INDEX_THREADS) as usize),
                        None => report.invalid_values.push(format!("indexThreads={v}")),
                    },
                    None => {}
                },
                _ => {
                    report.unknown_keys.push(key.clone());
                }
            }
        }

        report
    }
}

const MAX_EDITOR_SETTINGS_BYTES: u64 = 1_048_576;
/// Largest accepted `indexThreads`. Larger values are lowered to it.
const MAX_INDEX_THREADS: u64 = 64;

fn insert_editor_setting(
    normalized: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) {
    let key = key.strip_prefix("al.").unwrap_or(key);
    if matches!(key, "useOfficialLsp" | "useOfficialDap" | "dotnetPath") {
        return;
    }

    let parts = key.split('.').collect::<Vec<_>>();
    let mut current = normalized;
    for part in &parts[..parts.len().saturating_sub(1)] {
        let entry = current
            .entry((*part).to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        current = entry
            .as_object_mut()
            .expect("editor setting branch was normalized to an object");
    }
    if let Some(last) = parts.last() {
        current.insert((*last).to_string(), value.clone());
    }
}

fn is_al_setting_key(key: &str) -> bool {
    matches!(
        key,
        "enableCodeAnalysis"
            | "backgroundCodeAnalysis"
            | "diagnosticsScope"
            | "diagnosticsTrigger"
            | "codeAnalyzers"
            | "enableExternalRulesets"
            | "ruleSetPath"
            | "assemblyProbingPaths"
            | "outputAnalyzerStatistics"
            | "enableCodeActions"
            | "formatting"
            | "inlayHints"
            | "enableNativeLint"
            | "nativeLintRules"
            | "packageCachePath"
            | "appLocalFolderPaths"
            | "nugetFeeds"
            | "symbolsCountryRegion"
            | "useOnlyCustomFeeds"
            | "runLiveTests"
            | "compilationOptions"
            | "incrementalBuild"
            | "useOfficialCompiler"
            | "maxDocumentSizeBytes"
            | "indexThreads"
    )
}

/// Modeled keys whose value has the wrong shape, as (key, message).
fn validate_setting_shapes(
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Vec<(String, String)> {
    let mut issues = Vec::new();
    for (key, value) in settings {
        let valid = match key.as_str() {
            "enableCodeAnalysis"
            | "backgroundCodeAnalysis"
            | "enableExternalRulesets"
            | "outputAnalyzerStatistics"
            | "enableCodeActions"
            | "enableNativeLint"
            | "useOnlyCustomFeeds"
            | "runLiveTests"
            | "incrementalBuild" => value.is_boolean(),
            "useOfficialCompiler" => value.is_null() || value.is_boolean(),
            "diagnosticsScope" | "diagnosticsTrigger" => value.is_string(),
            "ruleSetPath" | "packageCachePath" | "symbolsCountryRegion" => {
                value.is_null() || value.is_string()
            }
            "codeAnalyzers" | "compilationOptions" => value.as_array().is_some_and(|values| {
                values
                    .iter()
                    .all(|item| item.as_str().is_some_and(|item| !item.is_empty()))
            }),
            "assemblyProbingPaths" | "appLocalFolderPaths" => {
                value.as_array().is_some_and(|values| {
                    values
                        .iter()
                        .all(|item| item.as_str().is_some_and(|item| !item.is_empty()))
                })
            }
            // Detailed child validation is performed by `merge_in_place` so
            // callers receive the precise dotted key rather than a duplicate
            // whole-object error.
            "formatting" => value.is_object(),
            "inlayHints" => value.as_object().is_some_and(|hints| {
                hints.iter().all(|(key, value)| {
                    matches!(key.as_str(), "parameterNames" | "returnTypes") && value.is_boolean()
                })
            }),
            "nativeLintRules" => value
                .as_object()
                .is_some_and(|rules| rules.values().all(serde_json::Value::is_boolean)),
            // Invalid individual entries are identified by index below.
            "nugetFeeds" => value.is_array(),
            "maxDocumentSizeBytes" => {
                value.is_null()
                    || value
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .is_some()
            }
            "indexThreads" => value.is_null() || value.as_u64().is_some_and(|value| value >= 1),
            _ => true,
        };
        if !valid {
            issues.push((key.clone(), format!("{key} has invalid value {value}")));
        }
    }
    issues
}

pub(crate) fn read_editor_settings_file(
    path: &Path,
) -> Result<Option<serde_json::Value>, ConfigLoadError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigLoadError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Err(ConfigLoadError::InvalidSettings {
            path: path.to_path_buf(),
            message: "path is not a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_EDITOR_SETTINGS_BYTES {
        return Err(ConfigLoadError::TooLarge {
            path: path.to_path_buf(),
            bytes: metadata.len(),
            cap: MAX_EDITOR_SETTINGS_BYTES,
        });
    }
    let source = std::fs::read_to_string(path).map_err(|source| ConfigLoadError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let value = serde_json::from_str(&strip_jsonc(crate::project::strip_utf8_bom(&source)))
        .map_err(|error| ConfigLoadError::InvalidJson {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    Ok(Some(value))
}

/// Remove JSONC comments and trailing commas without altering string contents.
/// Strip JSONC comments and trailing commas.
///
/// One implementation for the whole workspace lives in `al_types::jsonc`;
/// this wrapper keeps the local call sites short.
fn strip_jsonc(source: &str) -> String {
    al_types::jsonc::strip_json_comments(source)
}

fn merge_bool(obj: &serde_json::Map<String, serde_json::Value>, key: &str, target: &mut bool) {
    if let Some(v) = obj.get(key).and_then(|v| v.as_bool()) {
        *target = v;
    }
}

fn merge_optional_path(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    target: &mut Option<PathBuf>,
) {
    match obj.get(key) {
        Some(serde_json::Value::Null) => *target = None,
        Some(v) => {
            if let Some(s) = v.as_str() {
                *target = if s.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(s))
                };
            }
        }
        None => {}
    }
}

fn merge_optional_string(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    target: &mut Option<String>,
) {
    match obj.get(key) {
        Some(serde_json::Value::Null) => *target = None,
        Some(v) => {
            if let Some(s) = v.as_str() {
                *target = if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                };
            }
        }
        None => {}
    }
}

fn merge_string_array(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    target: &mut Vec<String>,
) {
    if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
        // Skip empty strings — consistent with `merge_optional_string`, which
        // treats `""` as "unset". An empty analyzer/option entry is never valid.
        *target = arr
            .iter()
            .filter_map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
}

fn merge_path_array(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    target: &mut Vec<PathBuf>,
) {
    if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
        // Skip empty strings — consistent with `merge_optional_path`, which
        // treats `""` as `None`. An empty path entry would become `PathBuf("")`
        // and is never a valid probing/local-folder location.
        *target = arr
            .iter()
            .filter_map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_threads_are_clamped() {
        let mut config = AlConfig::default();
        config.merge(&serde_json::json!({ "indexThreads": 100000 }));
        assert_eq!(config.index_threads, Some(64));
    }

    #[test]
    fn default_config_matches_ms_defaults() {
        let config = AlConfig::default();
        assert!(config.enable_code_analysis);
        assert!(config.background_code_analysis);
        assert!(config.code_analyzers.is_empty());
        assert!(!config.code_analyzers_set);
        assert!(!config.enable_external_rulesets);
        assert!(config.rule_set_path.is_none());
        assert!(config.assembly_probing_paths.is_empty());
        assert!(!config.output_analyzer_statistics);
        assert!(config.enable_code_actions);
        assert!(config.inlay_hints.parameter_names);
        assert!(!config.inlay_hints.return_types);
        assert!(config.package_cache_path.is_none());
        assert!(config.app_local_folder_paths.is_empty());
        assert!(config.nuget_feeds.is_empty());
        assert!(config.symbols_country_region.is_none());
        assert!(!config.use_only_custom_feeds);
        assert!(config.compilation_options.is_empty());
        assert!(!config.incremental_build);
        assert!(config.enable_native_lint);
        assert!(config.native_lint_rules.is_empty());
    }

    #[test]
    fn default_has_at_least_20_settings() {
        // Keep the public configuration surface covered as fields are added.
        let config = AlConfig::default();
        let json = serde_json::to_value(&config).unwrap();
        let obj = json.as_object().unwrap();
        assert!(obj.len() >= 20, "Expected 20+ settings, got {}", obj.len());
    }

    #[test]
    fn merge_updates_present_fields_only() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "enableCodeAnalysis": false,
            "codeAnalyzers": ["CodeCop", "AppSourceCop"]
        });
        let unknown = config.merge(&settings);

        assert!(!config.enable_code_analysis);
        assert_eq!(config.code_analyzers, vec!["CodeCop", "AppSourceCop"]);
        assert!(config.background_code_analysis);
        assert!(config.enable_code_actions);
        assert!(unknown.is_empty());
    }

    #[test]
    fn merge_formatting_settings_and_reports_invalid_values() {
        let mut config = AlConfig::default();
        let unknown = config.merge(&serde_json::json!({
            "formatting": {
                "blankLinesBetweenProcedures": "two",
                "maxLineLength": 96,
                "braceStyle": "sameLine",
                "sortProperties": true
            }
        }));

        assert!(
            unknown.is_empty(),
            "unexpected unknown settings: {unknown:?}"
        );
        assert_eq!(
            config.formatting.blank_lines_between_procedures,
            BlankLinesBetweenProcedures::Two
        );
        assert_eq!(config.formatting.max_line_length, 96);
        assert_eq!(config.formatting.brace_style, BraceStyle::SameLine);
        assert!(config.formatting.sort_properties);

        let unknown = config.merge(&serde_json::json!({
            "formatting": { "braceStyle": "diagonal", "extra": true }
        }));
        assert_eq!(
            unknown,
            vec![
                "formatting.braceStyle=\"diagonal\"".to_string(),
                "formatting.extra".to_string()
            ]
        );
        assert_eq!(config.formatting.brace_style, BraceStyle::SameLine);
    }

    #[test]
    fn merge_max_document_size_bytes() {
        // The per-document size cap defaults to unbounded, accepts an unsigned
        // integer, and supports a null reset.
        let mut config = AlConfig::default();
        assert_eq!(config.max_document_size_bytes, None);

        let unknown = config.merge(&serde_json::json!({ "maxDocumentSizeBytes": 1048576 }));
        assert_eq!(config.max_document_size_bytes, Some(1_048_576));
        assert!(unknown.is_empty());

        config.merge(&serde_json::json!({ "maxDocumentSizeBytes": null }));
        assert_eq!(config.max_document_size_bytes, None);

        config.max_document_size_bytes = Some(42);
        let unknown = config.merge(&serde_json::json!({ "maxDocumentSizeBytes": "huge" }));
        assert_eq!(config.max_document_size_bytes, Some(42));
        assert!(unknown
            .iter()
            .any(|k| k.starts_with("maxDocumentSizeBytes")));
    }

    #[test]
    fn merge_handles_nested_inlay_hints() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "inlayHints": {
                "parameterNames": false,
                "returnTypes": true
            }
        });
        config.merge(&settings);

        assert!(!config.inlay_hints.parameter_names);
        assert!(config.inlay_hints.return_types);
    }

    #[test]
    fn merge_empty_path_clears_option() {
        let mut config = AlConfig {
            package_cache_path: Some(PathBuf::from("/old/path")),
            ..AlConfig::default()
        };

        let settings = serde_json::json!({ "packageCachePath": "" });
        config.merge(&settings);

        assert!(config.package_cache_path.is_none());
    }

    #[test]
    fn merge_sets_path() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({ "packageCachePath": "/custom/cache" });
        config.merge(&settings);

        assert_eq!(
            config.package_cache_path,
            Some(PathBuf::from("/custom/cache"))
        );
    }

    #[test]
    fn serde_roundtrip() {
        let config = AlConfig {
            nuget_feeds: vec![NuGetFeedConfig {
                name: "Custom".to_string(),
                url: "https://example.com/nuget".to_string(),
            }],
            incremental_build: true,
            ..AlConfig::default()
        };

        let json = serde_json::to_string(&config).unwrap();
        let parsed: AlConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(config.enable_code_analysis, parsed.enable_code_analysis);
        assert_eq!(config.code_analyzers, parsed.code_analyzers);
        assert_eq!(config.package_cache_path, parsed.package_cache_path);
        assert_eq!(config.nuget_feeds, parsed.nuget_feeds);
        assert_eq!(config.incremental_build, parsed.incremental_build);
    }

    #[test]
    fn deserialize_from_partial_json() {
        let json = r#"{"enableCodeAnalysis": false}"#;
        let config: AlConfig = serde_json::from_str(json).unwrap();

        assert!(!config.enable_code_analysis);
        assert!(config.background_code_analysis);
        assert!(config.code_analyzers.is_empty());
        assert!(!config.code_analyzers_set);
    }

    #[test]
    fn merge_with_empty_object_changes_nothing() {
        let original = AlConfig::default();
        let mut config = AlConfig::default();
        config.merge(&serde_json::json!({}));

        assert_eq!(config.enable_code_analysis, original.enable_code_analysis);
        assert_eq!(config.code_analyzers, original.code_analyzers);
    }

    #[test]
    fn merge_reports_unknown_keys() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "enableCodeAnalysis": false,
            "fakeSetting": true,
            "anotherBogus": "value"
        });
        let unknown = config.merge(&settings);

        assert_eq!(unknown.len(), 2);
        assert!(unknown.contains(&"fakeSetting".to_string()));
        assert!(unknown.contains(&"anotherBogus".to_string()));
        assert!(
            config.enable_code_analysis,
            "invalid settings batches must not partially apply"
        );
    }

    #[test]
    fn merge_rejects_mixed_valid_and_invalid_batch_atomically() {
        let mut config = AlConfig::default();
        let issues = config.merge(&serde_json::json!({
            "enableCodeAnalysis": false,
            "incrementalBuild": "yes"
        }));

        assert!(issues
            .iter()
            .any(|issue| issue.contains("incrementalBuild")));
        assert!(config.enable_code_analysis);
        assert!(!config.incremental_build);
    }

    #[test]
    fn merge_new_semantic_settings() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "enableExternalRulesets": true,
            "ruleSetPath": "/rules/custom.ruleset.json",
            "assemblyProbingPaths": ["/extra/dlls", "/other/dlls"],
            "outputAnalyzerStatistics": true,
        });
        config.merge(&settings);

        assert!(config.enable_external_rulesets);
        assert_eq!(
            config.rule_set_path,
            Some(PathBuf::from("/rules/custom.ruleset.json"))
        );
        assert_eq!(config.assembly_probing_paths.len(), 2);
        assert!(config.output_analyzer_statistics);
    }

    #[test]
    fn merge_symbol_settings() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "appLocalFolderPaths": ["/apps/local"],
            "nugetFeeds": [
                {"name": "Custom Feed", "url": "https://feed.example.com/v3/index.json"}
            ],
            "symbolsCountryRegion": "w1",
            "useOnlyCustomFeeds": true,
        });
        config.merge(&settings);

        assert_eq!(
            config.app_local_folder_paths,
            vec![PathBuf::from("/apps/local")]
        );
        assert_eq!(config.nuget_feeds.len(), 1);
        assert_eq!(config.nuget_feeds[0].name, "Custom Feed");
        assert_eq!(config.symbols_country_region, Some("w1".to_string()));
        assert!(config.use_only_custom_feeds);
    }

    #[test]
    fn merge_compiler_settings() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "compilationOptions": ["/nowarn:AL0001", "/target:Cloud"],
            "incrementalBuild": true,
        });
        config.merge(&settings);

        assert_eq!(
            config.compilation_options,
            vec!["/nowarn:AL0001", "/target:Cloud"]
        );
        assert!(config.incremental_build);
    }

    #[test]
    fn nuget_feed_config_serde() {
        let feed = NuGetFeedConfig {
            name: "MyFeed".to_string(),
            url: "https://example.com/v3/index.json".to_string(),
        };
        let json = serde_json::to_string(&feed).unwrap();
        assert!(json.contains("\"name\":\"MyFeed\""));
        let parsed: NuGetFeedConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "MyFeed");
        assert_eq!(parsed.url, "https://example.com/v3/index.json");
    }

    #[test]
    fn merge_non_object_is_rejected_without_mutation() {
        let mut config = AlConfig::default();
        let unknown = config.merge(&serde_json::json!("not an object"));
        assert_eq!(unknown, vec!["settings root must be an object"]);
        assert!(config.enable_code_analysis);
    }

    #[test]
    fn use_official_compiler_is_three_state() {
        let mut config = AlConfig::default();
        assert_eq!(config.use_official_compiler, None);
        for (value, expected) in [
            (serde_json::json!(true), Some(true)),
            (serde_json::json!(false), Some(false)),
            (serde_json::Value::Null, None),
        ] {
            config.merge_editor_settings(&serde_json::json!({ "al.useOfficialCompiler": value }));
            assert_eq!(config.use_official_compiler, expected, "{value}");
        }
    }

    #[test]
    fn editor_settings_normalize_zed_dotted_and_nested_shapes() {
        let mut config = AlConfig::default();
        let unknown = config.merge_editor_settings(&serde_json::json!({
            "lsp": {
                "al-lsp": {
                    "settings": {
                        "al.useOfficialCompiler": true,
                        "al.packageCachePath": "custom-cache",
                        "al.appLocalFolderPaths": ["vendor"],
                        "al.inlayHints.parameterNames": true,
                        "al": {
                            "incrementalBuild": true
                        },
                        "al.useOfficialDap": true,
                        "al.dotnetPath": "/opt/dotnet"
                    }
                }
            }
        }));

        assert!(
            unknown.is_empty(),
            "extension-only keys are filtered: {unknown:?}"
        );
        assert_eq!(config.use_official_compiler, Some(true));
        assert!(config.incremental_build);
        assert_eq!(
            config.package_cache_path,
            Some(PathBuf::from("custom-cache"))
        );
        assert_eq!(config.app_local_folder_paths, vec![PathBuf::from("vendor")]);
        assert!(config.inlay_hints.parameter_names);
    }

    /// A `.vscode/settings.json` as Microsoft's AL extension leaves it: most
    /// `al.*` keys belong to that extension and are not modeled here.
    const MICROSOFT_AL_SETTINGS: &str = r#"{
        "al.codeAnalyzers": ["${CodeCop}", "${UICop}"],
        "al.enableCodeAnalysis": true,
        "al.ruleSetPath": "./rules.ruleset.json",
        "al.packageCachePath": "./.alpackages",
        "al.assemblyProbingPaths": ["./.netpackages"],
        "al.browser": "Edge",
        "al.backgroundCodeAnalysis": "File",
        "al.incrementalBuild": true,
        "al.enableCodeActions": true,
        "al.inlayhints.functionReturnTypes.enabled": true,
        "al.snippets": "Standard",
        "al.compilationOptions": {"generateReportLayout": true},
        "editor.formatOnSave": true
    }"#;

    #[test]
    fn unmodeled_al_keys_are_warnings_and_do_not_discard_the_file() {
        let value: serde_json::Value =
            serde_json::from_str(MICROSOFT_AL_SETTINGS).expect("valid JSON");
        let mut config = AlConfig::default();
        let report = config.merge_editor_settings_reporting(&value);

        assert!(
            report.root_error.is_none(),
            "unmodeled Microsoft AL keys must not fail the file"
        );
        assert!(
            report.unknown_keys.iter().any(|key| key == "browser"),
            "unmodeled keys should be reported: {:?}",
            report.unknown_keys
        );
        // Microsoft gives these two shared keys a different type: an enum
        // string and an object. Skipped and reported, not fatal.
        assert!(
            report
                .invalid_values
                .iter()
                .any(|issue| issue.starts_with("backgroundCodeAnalysis")),
            "{:?}",
            report.invalid_values
        );
        assert!(config.background_code_analysis, "the default is kept");
        assert_eq!(
            config.rule_set_path,
            Some(PathBuf::from("./rules.ruleset.json")),
            "keys that did parse must still apply"
        );
        assert_eq!(
            config.package_cache_path,
            Some(PathBuf::from("./.alpackages"))
        );
        assert_eq!(config.code_analyzers, vec!["${CodeCop}", "${UICop}"]);
        assert_eq!(
            config.assembly_probing_paths,
            vec![PathBuf::from("./.netpackages")]
        );
        assert!(config.incremental_build);
    }

    #[test]
    fn load_effective_accepts_a_microsoft_al_settings_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        std::fs::create_dir_all(dir.path().join(".vscode")).expect("create .vscode");
        std::fs::write(
            dir.path().join(".vscode/settings.json"),
            MICROSOFT_AL_SETTINGS,
        )
        .expect("write settings");

        let config = AlConfig::load_effective(dir.path())
            .expect("an unmodeled al.* key must not fail startup");
        assert_eq!(
            config.package_cache_path,
            Some(PathBuf::from("./.alpackages"))
        );
    }

    #[test]
    fn a_wrong_value_shape_in_editor_settings_skips_only_that_key() {
        let mut config = AlConfig::default();
        let report = config.merge_editor_settings_reporting(&serde_json::json!({
            "al.incrementalBuild": "yes",
            "al.enableCodeAnalysis": false
        }));

        assert!(
            report
                .invalid_values
                .iter()
                .any(|issue| issue.contains("incrementalBuild")),
            "{:?}",
            report.invalid_values
        );
        assert!(report.root_error.is_none());
        assert!(!config.incremental_build, "the bad value is not applied");
        assert!(
            !config.enable_code_analysis,
            "the keys that did parse still apply"
        );
    }

    #[test]
    fn editor_settings_with_a_non_object_root_are_rejected() {
        let mut config = AlConfig::default();
        let issues = config.merge_editor_settings(&serde_json::json!("not an object"));
        assert_eq!(issues, vec!["settings root must be an object"]);
        assert!(config.enable_code_analysis);
    }

    #[test]
    fn the_projects_own_settings_file_stays_strict() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"enableCodeAnalysis": false, "typoKey": true}"#)
            .expect("write settings");

        let error = AlConfig::load(&path).expect_err("an unknown key is an error here");
        assert!(error.to_string().contains("typoKey"), "{error}");
    }

    #[test]
    fn full_editor_settings_ignore_unrelated_editor_keys() {
        let mut config = AlConfig::default();
        let issues = config.merge_editor_settings(&serde_json::json!({
            "editor.fontSize": 14,
            "files.exclude": {"target": true},
            "al.enableCodeAnalysis": false
        }));

        assert!(issues.is_empty(), "{issues:?}");
        assert!(!config.enable_code_analysis);
    }

    #[test]
    fn jsonc_reader_preserves_strings_and_accepts_comments_and_trailing_commas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{
                // line comment
                "lsp": {
                    "al-lsp": {
                        "settings": {
                            "al.nugetFeeds": [{
                                "name": "Feed",
                                "url": "https://example.test/a//b",
                            }],
                            /* block
                               comment */
                            "al.useOfficialCompiler": true,
                        },
                    },
                },
            }"#,
        )
        .unwrap();

        let value = read_editor_settings_file(&path)
            .expect("valid JSONC")
            .expect("settings file exists");
        let mut config = AlConfig::default();
        let unknown = config.merge_editor_settings(&value);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(config.use_official_compiler, Some(true));
        assert_eq!(config.nuget_feeds.len(), 1);
        assert_eq!(config.nuget_feeds[0].url, "https://example.test/a//b");
    }

    #[test]
    fn persist_and_load_roundtrip() {
        let config = AlConfig {
            enable_code_analysis: false,
            incremental_build: true,
            ..AlConfig::default()
        };

        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("al-lsp").join("settings.json");

        config.persist(&path).expect("persist should succeed");
        assert!(path.exists(), "settings file should exist after persist");

        let loaded = AlConfig::load(&path)
            .expect("load should succeed")
            .expect("settings file exists");
        assert!(!loaded.enable_code_analysis);
        assert!(loaded.incremental_build);
    }

    #[test]
    fn persist_errors_when_path_has_no_parent() {
        // A bare root path has no parent directory; persist must surface an
        // error rather than silently writing a cwd-relative temp file.
        let config = AlConfig::default();
        let err = config.persist(Path::new("/")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn merge_path_array_rejects_empty_strings_atomically() {
        let mut config = AlConfig::default();
        let original = config.assembly_probing_paths.clone();
        let issues = config.merge(&serde_json::json!({
            "assemblyProbingPaths": ["/valid", "", "/other"]
        }));
        assert!(!issues.is_empty());
        assert_eq!(config.assembly_probing_paths, original);
    }

    #[test]
    fn merge_string_array_rejects_empty_strings_atomically() {
        let mut config = AlConfig::default();
        let original = config.code_analyzers.clone();
        let issues = config.merge(&serde_json::json!({
            "codeAnalyzers": ["CodeCop", "", "UICop"]
        }));
        assert!(!issues.is_empty());
        assert_eq!(config.code_analyzers, original);
    }

    #[test]
    fn empty_code_analyzers_setting_is_explicit_and_unset_is_not() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("app.json"), "{}").unwrap();
        let mut unset = AlConfig::default();
        unset.merge(&serde_json::json!({}));
        assert_eq!(
            unset.effective_code_analyzers(root.path()),
            ["CodeCop", "PerTenantExtensionCop", "UICop"]
        );
        let mut empty = AlConfig::default();
        empty.merge(&serde_json::json!({"codeAnalyzers": []}));
        assert!(empty.effective_code_analyzers(root.path()).is_empty());
        let mut listed = AlConfig::default();
        listed.merge(&serde_json::json!({"codeAnalyzers": ["UICop"]}));
        assert_eq!(listed.effective_code_analyzers(root.path()), ["UICop"]);
    }

    #[test]
    fn load_returns_none_for_missing_file() {
        let path = PathBuf::from("/tmp/al-lsp-test-nonexistent-xyz/settings.json");
        let result = AlConfig::load(&path);
        assert!(result.expect("missing file is valid absence").is_none());
    }

    #[test]
    fn load_returns_error_for_invalid_json() {
        let path = std::env::temp_dir().join("al-lsp-test-bad.json");
        std::fs::write(&path, b"not valid json").unwrap();
        let result = AlConfig::load(&path);
        assert!(matches!(result, Err(ConfigLoadError::InvalidJson { .. })));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_returns_error_for_non_object_json() {
        let path = std::env::temp_dir().join("al-lsp-test-array.json");
        std::fs::write(&path, b"[]").unwrap();
        let result = AlConfig::load(&path);
        assert!(matches!(
            result,
            Err(ConfigLoadError::InvalidSettings { .. })
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_returns_error_for_invalid_setting_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"incrementalBuild":"yes"}"#).unwrap();

        let result = AlConfig::load(&path);
        assert!(matches!(
            result,
            Err(ConfigLoadError::InvalidSettings { .. })
        ));
    }

    #[test]
    fn editor_settings_reader_returns_error_for_malformed_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{not json").unwrap();

        let result = read_editor_settings_file(&path);
        assert!(matches!(result, Err(ConfigLoadError::InvalidJson { .. })));
    }

    #[test]
    fn settings_with_a_bom_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "\u{feff}{\"al.useOfficialCompiler\": false}").unwrap();

        let value = read_editor_settings_file(&path)
            .expect("a BOM-prefixed settings file reads")
            .expect("settings file exists");
        let mut config = AlConfig::default();
        assert!(config.merge_editor_settings(&value).is_empty());
        assert_eq!(config.use_official_compiler, Some(false));

        // AlConfig::load takes the bare camelCase keys it persists, not the dotted editor keys.
        std::fs::write(&path, "\u{feff}{\"useOfficialCompiler\": false}").unwrap();
        let loaded = AlConfig::load(&path)
            .expect("a BOM-prefixed settings file loads")
            .expect("settings file exists");
        assert_eq!(loaded.use_official_compiler, Some(false));
    }

    #[test]
    fn default_settings_path_is_some() {
        // Should return Some as long as HOME or XDG_CONFIG_HOME is set
        // (always true in test environments)
        let path = AlConfig::default_settings_path();
        assert!(path.is_some());
        let p = path.unwrap();
        assert!(p.to_str().unwrap().contains("al-lsp"));
        assert!(p.to_str().unwrap().ends_with("settings.json"));
    }

    #[cfg(windows)]
    #[test]
    fn default_settings_path_uses_appdata_on_windows() {
        // Other tests read these variables, so put them back afterwards.
        let saved =
            ["XDG_CONFIG_HOME", "HOME", "APPDATA"].map(|name| (name, std::env::var_os(name)));
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("HOME");
        std::env::set_var("APPDATA", r"C:\Users\test\AppData\Roaming");

        let path = AlConfig::default_settings_path();

        for (name, value) in saved {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
        assert_eq!(
            path,
            Some(
                PathBuf::from(r"C:\Users\test\AppData\Roaming")
                    .join("al-lsp")
                    .join("settings.json")
            )
        );
    }

    #[test]
    fn is_lint_rule_enabled_defaults_all_on() {
        let config = AlConfig::default();
        assert!(config.is_lint_rule_enabled("AL-L001"));
        assert!(config.is_lint_rule_enabled("AL-L018"));
        assert!(config.is_lint_rule_enabled("AL-L999")); // unknown rule enabled by default
    }

    #[test]
    fn is_lint_rule_enabled_master_toggle_off() {
        let config = AlConfig {
            enable_native_lint: false,
            ..AlConfig::default()
        };
        assert!(!config.is_lint_rule_enabled("AL-L001"));
        assert!(!config.is_lint_rule_enabled("AL-L010"));
    }

    #[test]
    fn is_lint_rule_enabled_per_rule_override() {
        let mut config = AlConfig::default();
        config
            .native_lint_rules
            .insert("AL-L001".to_string(), false);
        config.native_lint_rules.insert("AL-L002".to_string(), true);
        assert!(!config.is_lint_rule_enabled("AL-L001"));
        assert!(config.is_lint_rule_enabled("AL-L002"));
        assert!(config.is_lint_rule_enabled("AL-L003")); // absent = default on
    }

    #[test]
    fn merge_lint_settings() {
        let mut config = AlConfig::default();
        let settings = serde_json::json!({
            "enableNativeLint": false,
            "nativeLintRules": {
                "AL-L001": false,
                "AL-L007": true
            }
        });
        config.merge(&settings);

        assert!(!config.enable_native_lint);
        assert_eq!(config.native_lint_rules.get("AL-L001"), Some(&false));
        assert_eq!(config.native_lint_rules.get("AL-L007"), Some(&true));
    }

    #[test]
    fn merge_lint_rules_are_additive() {
        let mut config = AlConfig::default();
        config
            .native_lint_rules
            .insert("AL-L001".to_string(), false);
        config.merge(&serde_json::json!({"nativeLintRules": {"AL-L002": false}}));
        assert_eq!(config.native_lint_rules.get("AL-L001"), Some(&false));
        assert_eq!(config.native_lint_rules.get("AL-L002"), Some(&false));
    }

    #[test]
    fn merge_diagnostics_trigger() {
        let mut config = AlConfig::default();
        assert_eq!(config.diagnostics_trigger, DiagnosticsTrigger::Continuous);

        config.merge(&serde_json::json!({"diagnosticsTrigger": "onSave"}));
        assert_eq!(config.diagnostics_trigger, DiagnosticsTrigger::OnSave);

        config.merge(&serde_json::json!({"diagnosticsTrigger": "continuous"}));
        assert_eq!(config.diagnostics_trigger, DiagnosticsTrigger::Continuous);
    }

    #[test]
    fn merge_diagnostics_scope() {
        let mut config = AlConfig::default();
        assert_eq!(config.diagnostics_scope, DiagnosticsScope::Project);

        config.merge(&serde_json::json!({"diagnosticsScope": "openFiles"}));
        assert_eq!(config.diagnostics_scope, DiagnosticsScope::OpenFiles);

        config.merge(&serde_json::json!({"diagnosticsScope": "project"}));
        assert_eq!(config.diagnostics_scope, DiagnosticsScope::Project);
    }
}
