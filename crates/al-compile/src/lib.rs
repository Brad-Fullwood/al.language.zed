//! AL project compilation via `dotnet alc`.
//!
//! Provides the shared compiler process policy and structured diagnostics used
//! by CLI, LSP, and debugger build requests.

use std::path::{Path, PathBuf};

use al_project::toolchain::AlToolchain;
use serde::Serialize;

use al_project::errors::AlError;

/// Default cap on one `alc` process. Non-positive overrides disable it.
const DEFAULT_COMPILE_TIMEOUT_SECS: u64 = 600;

/// Interactive commands have a separate ceiling even when an administrator
/// extends or disables the per-process timeout for standalone builds.
pub const COMMAND_LIMIT: std::time::Duration =
    std::time::Duration::from_secs(DEFAULT_COMPILE_TIMEOUT_SECS);

pub(crate) fn compile_timeout() -> Result<Option<std::time::Duration>, String> {
    let default_timeout = Some(std::time::Duration::from_secs(DEFAULT_COMPILE_TIMEOUT_SECS));
    match std::env::var("AL_COMPILE_TIMEOUT_SECS") {
        Ok(s) => match s.trim().parse::<i64>() {
            Ok(n) if n <= 0 => Ok(None),
            Ok(n) => Ok(Some(std::time::Duration::from_secs(n as u64))),
            Err(_) => Err(format!(
                "AL_COMPILE_TIMEOUT_SECS must be an integer, got {s:?}"
            )),
        },
        Err(std::env::VarError::NotPresent) => Ok(default_timeout),
        Err(error) => Err(format!("invalid AL_COMPILE_TIMEOUT_SECS: {error}")),
    }
}

/// Error from running a configured `alc` command under the shared cancellation
/// policy ([`run_alc_with_timeout`]). Each caller maps these to its own error type.
pub(crate) enum AlcRunError {
    /// Spawning or awaiting the `alc` child failed.
    Spawn(std::io::Error),
    /// The compile exceeded the `AL_COMPILE_TIMEOUT_SECS` cap (seconds).
    Timeout(u64),
    InvalidTimeout(String),
}

/// Run a fully-configured `alc` command under the shared cancellation policy:
/// piped stdio, `kill_on_drop` (SIGKILL when the awaiting future is dropped —
/// covers the timeout branch and upstream task cancellation such as
/// `$/cancelRequest`), and the `AL_COMPILE_TIMEOUT_SECS` cap. Centralized so the
/// daemon build path (`compile_project`) and the DAP compile path share timeout
/// and child-process handling.
pub(crate) async fn run_alc_with_timeout(
    cmd: tokio::process::Command,
) -> Result<std::process::Output, AlcRunError> {
    run_child(cmd, compile_timeout().map_err(AlcRunError::InvalidTimeout)?).await
}

async fn run_child(
    mut cmd: tokio::process::Command,
    timeout: Option<std::time::Duration>,
) -> Result<std::process::Output, AlcRunError> {
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    let child = cmd.spawn().map_err(AlcRunError::Spawn)?;
    match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(result) => result.map_err(AlcRunError::Spawn),
            Err(_) => {
                tracing::warn!(
                    timeout_secs = timeout.as_secs(),
                    "alc compilation exceeded timeout — killed child process"
                );
                Err(AlcRunError::Timeout(timeout.as_secs()))
            }
        },
        None => child.wait_with_output().await.map_err(AlcRunError::Spawn),
    }
}

/// Settings from `AlConfig` that map directly onto extra `alc` command-line
/// flags. Constructed by the daemon build dispatchers from the workspace
/// config and passed into [`compile_project_with_analyzers`] so they reach
/// the real compiler instead of being parsed and ignored.
///
/// Defaults to "no extra flags" so [`compile_project`] and the publish path
/// keep their prior behaviour.
#[derive(Debug, Clone, Default)]
pub struct CompilationConfigOptions {
    /// `al.compilationOptions` — raw extra args appended verbatim to `alc`
    /// (e.g. `/nowarn:AL0432`, `/target:Cloud`). Passed through unmodified so
    /// users can reach any alc switch we don't model explicitly.
    pub compilation_options: Vec<String>,
    /// `al.incrementalBuild`: a VS Code language server option. `alc /help`
    /// (18.1) has no incremental switch, so nothing is emitted.
    pub incremental_build: bool,
    /// `al.enableExternalRulesets` — master gate for [`Self::rule_set_path`].
    /// The ruleset is only forwarded to `alc` when this is `true`, mirroring
    /// the Microsoft AL toggle that must be on for an external ruleset to be
    /// honoured. With it `false`, a configured `rule_set_path` is ignored.
    pub enable_external_rulesets: bool,
    /// `al.ruleSetPath` — emits `/ruleset:<path>` (requires
    /// [`Self::enable_external_rulesets`]).
    pub rule_set_path: Option<PathBuf>,
    /// `al.assemblyProbingPaths` — emits one `/assemblyprobingpaths:<path>`
    /// per entry.
    pub assembly_probing_paths: Vec<PathBuf>,
    /// `al.outputAnalyzerStatistics`: a VS Code language server option. `alc /help`
    /// (18.1) has no such switch, so nothing is emitted.
    pub output_analyzer_statistics: bool,
}

impl CompilationConfigOptions {
    /// Build extra `alc` arguments in stable order.
    pub fn to_alc_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for opt in &self.compilation_options {
            args.push(opt.clone());
        }
        // al.incrementalBuild and al.outputAnalyzerStatistics are read by the
        // Microsoft language server, not by alc (AL1009 "Unrecognized option").
        // Checked `alc /help`: no equivalent switch, so they are accepted from the
        // shared .vscode/settings.json and not forwarded.
        if self.incremental_build || self.output_analyzer_statistics {
            tracing::debug!(
                incremental_build = self.incremental_build,
                output_analyzer_statistics = self.output_analyzer_statistics,
                "alc has no switch for al.incrementalBuild or al.outputAnalyzerStatistics, not forwarded"
            );
        }
        if self.enable_external_rulesets {
            if let Some(path) = &self.rule_set_path {
                args.push(format!("/ruleset:{}", path.display()));
            }
        }
        for path in &self.assembly_probing_paths {
            args.push(format!("/assemblyprobingpaths:{}", path.display()));
        }
        args
    }
}

impl From<&al_project::config::AlConfig> for CompilationConfigOptions {
    fn from(config: &al_project::config::AlConfig) -> Self {
        Self {
            compilation_options: config.compilation_options.clone(),
            incremental_build: config.incremental_build,
            enable_external_rulesets: config.enable_external_rulesets,
            rule_set_path: config.rule_set_path.clone(),
            assembly_probing_paths: config.assembly_probing_paths.clone(),
            output_analyzer_statistics: config.output_analyzer_statistics,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileResult {
    /// Whether compilation succeeded (exit code 0).
    pub success: bool,
    /// Path to the produced .app file (if successful).
    pub app_path: Option<PathBuf>,
    pub diagnostics: Vec<CompileDiagnostic>,
    /// Raw compiler output (stdout + stderr).
    pub output: String,
    /// Native phase timings. Microsoft `alc` does not expose equivalent phases.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<al_emit::BuildTimings>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileDiagnostic {
    pub file: String,
    pub line: u32,
    pub column: u32,
    /// Optional one-based end position. Native verification supplies exact
    /// ranges; `alc` text output supplies only a start position.
    pub end_line: Option<u32>,
    pub end_column: Option<u32>,
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

/// Compile an AL project using `dotnet alc`.
///
/// Returns a structured `CompileResult` with success/failure, the .app path,
/// and parsed diagnostics. Does NOT fail on compilation errors — those are
/// returned as diagnostics in the result.
///
/// Uses `tokio::process::Command` to avoid blocking the tokio worker thread
/// during what can be a 30+ second compilation.
/// Optional list of analyzer names to enable (e.g., ["CodeCop", "AppSourceCop"]).
/// If None, all available analyzers are used.
pub async fn compile_project(
    toolchain: &AlToolchain,
    project_root: &Path,
    package_cache: Option<&Path>,
) -> Result<CompileResult, AlError> {
    compile_project_with_analyzers(
        toolchain,
        project_root,
        package_cache,
        None,
        &CompilationConfigOptions::default(),
    )
    .await
}

pub async fn compile_project_with_analyzers(
    toolchain: &AlToolchain,
    project_root: &Path,
    package_cache: Option<&Path>,
    analyzer_filter: Option<&[String]>,
    config_options: &CompilationConfigOptions,
) -> Result<CompileResult, AlError> {
    if !project_root.join("app.json").is_file() {
        return Err(AlError::DocumentNotOpen(format!(
            "No app.json found in {}",
            project_root.display()
        )));
    }

    // Canonicalization enforces the output-directory boundary.
    let project_root_buf = std::fs::canonicalize(project_root)?;
    let project_root = project_root_buf.as_path();

    // A random name, not `<pid>.<seq>`: a SIGKILL during an alc compile leaves
    // the directory behind, and `create_dir` then failed with a bare
    // `File exists` for the next process assigned that pid, with no hint about
    // what to delete.
    let tmp_guard = tempfile::Builder::new()
        .prefix(".al-build-tmp.")
        .tempdir_in(project_root)?;
    let out_dir = tmp_guard.path();

    // A `dotnet` inside the project runs with the runtime beside it, which a
    // running process does not stamp, so trust is decided again here.
    let dotnet = al_project::trust::enforce_dotnet_path_before_spawn(project_root);
    if let Some(advisory) = &dotnet.advisory {
        tracing::warn!("{advisory}");
    }
    let mut cmd = al_project::toolchain::dotnet_command_async(&dotnet.program, &toolchain.alc);
    cmd.arg(format!("/project:{}", project_root.display()));
    let out_file_name = manifest_app_filename(project_root)?;
    cmd.arg(format!("/out:{}", out_dir.join(&out_file_name).display()));

    let pkg_dir = package_cache
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.join(".alpackages"));
    if pkg_dir.is_dir() {
        cmd.arg(format!("/packagecachepath:{}", pkg_dir.display()));
    }

    let analyzer_paths = resolve_analyzer_paths(
        toolchain,
        analyzer_filter,
        project_root,
        &config_options.assembly_probing_paths,
    )?;
    if !analyzer_paths.is_empty() {
        if let Some(path) = analyzer_paths.iter().find(|path| path.contains(',')) {
            return Err(AlError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("analyzer path contains a comma: {path}"),
            )));
        }
        cmd.arg(format!("/analyzer:{}", analyzer_paths.join(",")));
    }

    for arg in config_options.to_alc_args() {
        cmd.arg(arg);
    }

    // Shared cancel/timeout policy (kill_on_drop + AL_COMPILE_TIMEOUT_SECS) lives
    // in run_alc_with_timeout so the DAP compile path can't drift from it.
    let output = match run_alc_with_timeout(cmd).await {
        Ok(o) => o,
        Err(AlcRunError::Spawn(e)) => return Err(e.into()),
        Err(AlcRunError::Timeout(secs)) => return Err(AlError::BuildTimeout(secs)),
        Err(AlcRunError::InvalidTimeout(message)) => {
            return Err(AlError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                message,
            )))
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    let diagnostics = parse_alc_output(&combined);

    // Move the package named in `/out:` into the project only after a successful
    // compiler exit. Never select an unrelated artifact from the temp directory.
    let app_path = if output.status.success() {
        let expected_output = out_dir.join(&out_file_name);
        let produced = expected_output.is_file().then_some(expected_output);
        if let Some(src) = produced {
            {
                // A produced .app path always has a file name; if it somehow
                // doesn't (root path / "..") it's a path error, not a timeout.
                // Report it as an Io error so callers see the true failure mode.
                let file_name = match src.file_name() {
                    Some(n) => n.to_os_string(),
                    None => {
                        return Err(AlError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("produced .app path has no file name: {}", src.display()),
                        )))
                    }
                };
                let dst = project_root.join(&file_name);
                match std::fs::rename(&src, &dst) {
                    Ok(()) => Some(dst),
                    Err(rename_err) => {
                        // rename(2) can fail across mount boundaries (EXDEV) or
                        // on some filesystems even within the same mount. Fall
                        // back to a copy so the artefact still lands in
                        // project_root. We must NOT return `src` here: the
                        // TmpDirGuard below deletes the tmp dir, so a returned
                        // tmp path would dangle (the consumer in publish.rs
                        // would then fail reading a deleted file).
                        match std::fs::copy(&src, &dst) {
                            Ok(_) => {
                                tracing::warn!(
                                    src = %src.display(),
                                    dst = %dst.display(),
                                    error = %rename_err,
                                    "alc build: rename of .app to project root failed; recovered via copy"
                                );
                                Some(dst)
                            }
                            Err(copy_err) => {
                                // Neither rename nor copy worked; the tmp dir is
                                // about to be swept, so we cannot hand back a
                                // valid path. Surface the failure as an error
                                // rather than returning a path that won't exist.
                                tracing::error!(
                                    src = %src.display(),
                                    dst = %dst.display(),
                                    rename_error = %rename_err,
                                    copy_error = %copy_err,
                                    "alc build: failed to move .app from tmp dir to project root (rename and copy both failed); artefact lost"
                                );
                                return Err(AlError::Io(std::io::Error::other(format!(
                                    "failed to deliver built .app to {}: rename failed ({rename_err}), copy failed ({copy_err})",
                                    dst.display()
                                ))));
                            }
                        }
                    }
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let expected_output = out_dir.join(&out_file_name);
    // TmpDirGuard drops here — sweeps `out_dir` if it was the tmp dir. The
    // .app has already been moved out on success; everything else (logs,
    // intermediates) is alc transient state that we don't keep.
    drop(tmp_guard);

    let (success, diagnostics) = delivered_result(
        output.status.success(),
        app_path.as_deref(),
        &expected_output,
        diagnostics,
    );
    Ok(CompileResult {
        success,
        app_path,
        diagnostics,
        output: combined,
        timings: None,
    })
}

/// The build outcome once the package is known. alc can exit 0 without
/// writing the file `/out:` names, and that is a failed build with one error.
fn delivered_result(
    status_ok: bool,
    app_path: Option<&Path>,
    expected_output: &Path,
    mut diagnostics: Vec<CompileDiagnostic>,
) -> (bool, Vec<CompileDiagnostic>) {
    if status_ok && app_path.is_none() {
        diagnostics.push(CompileDiagnostic {
            file: "app.json".to_string(),
            line: 0,
            column: 0,
            end_line: None,
            end_column: None,
            severity: DiagnosticSeverity::Error,
            code: "ALN0000".to_string(),
            message: format!(
                "alc exited 0 but wrote no package at {}",
                expected_output.display()
            ),
        });
    }
    (status_ok && app_path.is_some(), diagnostics)
}

fn resolve_analyzer_paths(
    toolchain: &AlToolchain,
    analyzer_filter: Option<&[String]>,
    project_root: &Path,
    assembly_probing_paths: &[PathBuf],
) -> Result<Vec<String>, AlError> {
    let mut paths = Vec::<PathBuf>::new();

    if let Some(filter) = analyzer_filter {
        let search =
            al_project::analyzers::CustomAnalyzerSearch::new(project_root, assembly_probing_paths);
        for requested in filter {
            let requested = requested.trim();
            let builtin =
                al_project::analyzers::builtin_analyzer_path(&toolchain.analyzers, requested);
            let resolved = if let Some(path) = builtin {
                if !path.is_file() {
                    return Err(analyzer_configuration_error(format!(
                        "requested built-in analyzer '{requested}' is not installed at {}",
                        path.display()
                    )));
                }
                path.to_path_buf()
            } else if let Some(path) = toolchain.analyzers.custom.iter().find(|path| {
                let path_text = path.to_string_lossy();
                path_text.eq_ignore_ascii_case(requested)
                    || path
                        .file_stem()
                        .is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(requested))
            }) {
                if !path.is_file() {
                    return Err(analyzer_configuration_error(format!(
                        "configured analyzer '{}' is not a file",
                        path.display()
                    )));
                }
                path.clone()
            } else {
                search
                    .resolve(requested)
                    .map_err(|error| analyzer_configuration_error(error.to_string()))?
                .ok_or_else(|| {
                    analyzer_configuration_error(format!(
                        "requested analyzer '{requested}' could not be found in the project, probing paths, NuGet cache, or common editor extension locations"
                    ))
                })?
            };
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
    } else {
        // No analyzer list reached the build. Microsoft's AL extension has no
        // default and runs none, so the set follows the project's target
        // instead of every cop (AppSourceCop fails a per-tenant app).
        // A cop missing from the toolchain is skipped, not an error.
        for name in al_project::analyzers::default_code_analyzers(project_root) {
            let path = al_project::analyzers::builtin_analyzer_path(&toolchain.analyzers, &name)
                .filter(|path| path.is_file());
            if let Some(path) = path {
                if !paths.iter().any(|existing| existing == path) {
                    paths.push(path.to_path_buf());
                }
            }
        }
        for path in &toolchain.analyzers.custom {
            if path.is_file() && !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }

    Ok(paths
        .into_iter()
        .map(|path| path.display().to_string())
        .collect())
}

fn analyzer_configuration_error(message: String) -> AlError {
    AlError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// Parse alc compiler output into structured diagnostics.
///
/// alc output format: `file(line,col): error CODE: message`
/// Find the byte offsets of the `(` and `)` that wrap the `<line>,<col>`
/// coordinate pair in an alc diagnostic line, choosing the rightmost
/// candidate so that earlier `(` characters in the path component do not
/// steal the match. Returns `None` when the line has no recognisable
/// coordinate-pair-followed-by-severity shape.
fn find_diagnostic_coord_span(line: &str) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut search_from = bytes.len();
    while let Some(rel_close) = line[..search_from].rfind(')') {
        let close = rel_close;
        // The coord span must be followed by `: <severity> ` (where severity
        // is `error` / `warning` / `info`). Validate before locating the
        // matching `(`.
        let after = line.get(close + 1..).map(|s| s.trim_start())?;
        let after_colon = match after.strip_prefix(':') {
            Some(rest) => rest.trim_start(),
            None => {
                search_from = close;
                continue;
            }
        };
        let has_severity = ["error", "warning", "info"]
            .iter()
            .any(|sev| after_colon.starts_with(sev));
        if !has_severity {
            search_from = close;
            continue;
        }
        if let Some(open_rel) = line[..close].rfind('(') {
            let payload = &line[open_rel + 1..close];
            if !payload.is_empty() && payload.split(',').all(|s| s.trim().parse::<u32>().is_ok()) {
                return Some((open_rel, close));
            }
        }
        search_from = close;
    }
    None
}

/// Parse an alc diagnostic that has no `(line,col)`, such as
/// `error AL1022: A package with publisher ...` for a missing dependency or
/// `error AL1006: Metadata file ... could not be found` for an analyzer.
/// alc prints these for the project, so a line without a file prefix is
/// reported on `app.json` at line 0. The code must look like `AL1022` so
/// that other output that starts with a severity word is not taken.
fn parse_unlocated_diagnostic_line(line: &str) -> Option<CompileDiagnostic> {
    let line = line.trim();
    let severities = [
        ("error", DiagnosticSeverity::Error),
        ("warning", DiagnosticSeverity::Warning),
        ("info", DiagnosticSeverity::Info),
    ];
    let (file, severity, rest) = severities.into_iter().find_map(|(word, severity)| {
        if let Some(rest) = line.strip_prefix(word).and_then(|r| r.strip_prefix(' ')) {
            return Some(("app.json".to_string(), severity, rest));
        }
        let marker = format!(": {word} ");
        let at = line.find(&marker)?;
        Some((line[..at].to_string(), severity, &line[at + marker.len()..]))
    })?;
    let (code, message) = rest.split_once(':')?;
    let letters = code.trim_end_matches(|c: char| c.is_ascii_digit());
    let is_code = !letters.is_empty()
        && letters.len() < code.len()
        && letters.chars().all(|c| c.is_ascii_uppercase());
    if !is_code || file.is_empty() {
        return None;
    }
    Some(CompileDiagnostic {
        file,
        line: 0,
        column: 0,
        end_line: None,
        end_column: None,
        severity,
        code: code.to_string(),
        message: message.trim().to_string(),
    })
}

fn parse_alc_output(output: &str) -> Vec<CompileDiagnostic> {
    let mut diagnostics = Vec::new();

    for line in output.lines() {
        if let Some(diag) = parse_diagnostic_line(line) {
            diagnostics.push(diag);
        }
    }

    diagnostics
}

/// Parse a single alc diagnostic line.
///
/// Format: `path/file.al(10,5): error AL0001: Some message`
///
/// Paths can contain `(` (e.g. `Project (Old)/Foo.al`). Scan for the
/// rightmost `(<digits>,<digits>):` followed by a severity keyword instead
/// of the first `(`, so the path keeps its embedded parentheses.
fn parse_diagnostic_line(line: &str) -> Option<CompileDiagnostic> {
    let Some((paren_open, paren_close)) = find_diagnostic_coord_span(line) else {
        return parse_unlocated_diagnostic_line(line);
    };
    let coords = &line[paren_open + 1..paren_close];
    let mut parts = coords.split(',');
    let line_num: u32 = parts.next()?.trim().parse().ok()?;
    let col_num: u32 = parts.next()?.trim().parse().ok()?;

    let file = line[..paren_open].to_string();

    let rest = line[paren_close + 1..].trim();
    let rest = rest.strip_prefix(':')?;
    let rest = rest.trim();

    let (severity, rest) = if let Some(r) = rest.strip_prefix("error") {
        (DiagnosticSeverity::Error, r.trim())
    } else if let Some(r) = rest.strip_prefix("warning") {
        (DiagnosticSeverity::Warning, r.trim())
    } else {
        let r = rest.strip_prefix("info")?;
        (DiagnosticSeverity::Info, r.trim())
    };

    let (code, message) = if let Some(colon_pos) = rest.find(':') {
        let code = rest[..colon_pos].trim().to_string();
        let message = rest[colon_pos + 1..].trim().to_string();
        (code, message)
    } else {
        (String::new(), rest.to_string())
    };

    Some(CompileDiagnostic {
        file,
        line: line_num,
        column: col_num,
        end_line: None,
        end_column: None,
        severity,
        code,
        message,
    })
}

/// Compile via the verified pure-Rust `.app` pipeline — no Microsoft `alc`, no
/// C# bridge. Native syntax/project/binding checks run before package assembly;
/// blocking diagnostics prevent the output file from being replaced.
pub fn native_compile(project_root: &Path) -> CompileResult {
    native_compile_with_packages(project_root, None)
}

/// Compile through the native emitter using the exact dependency package set
/// selected by the workspace/project configuration.
///
/// `None` preserves the standalone `<project>/.alpackages` behavior. `Some`
/// (including an empty slice) is exact and never falls back implicitly.
pub fn native_compile_with_packages(
    project_root: &Path,
    dependency_packages: Option<&[PathBuf]>,
) -> CompileResult {
    let compile_started = std::time::Instant::now();
    let timestamp = al_emit::now_timestamp();
    let version = concat!("native-emit/", env!("CARGO_PKG_VERSION"));
    let fail = |msg: String,
                diagnostics: Vec<CompileDiagnostic>,
                timings: Option<al_emit::BuildTimings>| CompileResult {
        success: false,
        app_path: None,
        diagnostics,
        output: msg,
        timings,
    };
    match al_emit::build_verified_app_from_project_with_packages(
        project_root,
        version,
        &timestamp,
        dependency_packages,
    ) {
        Ok(verified) => {
            let mut timings = verified.timings;
            let diagnostics = verified
                .diagnostics
                .into_iter()
                .map(|diagnostic| CompileDiagnostic {
                    file: diagnostic.file,
                    line: diagnostic.line,
                    column: diagnostic.column,
                    end_line: Some(diagnostic.end_line),
                    end_column: Some(diagnostic.end_column),
                    severity: match diagnostic.severity {
                        al_emit::VerificationSeverity::Error => DiagnosticSeverity::Error,
                        al_emit::VerificationSeverity::Warning => DiagnosticSeverity::Warning,
                        al_emit::VerificationSeverity::Info => DiagnosticSeverity::Info,
                    },
                    code: diagnostic.code.to_string(),
                    message: diagnostic.message,
                })
                .collect::<Vec<_>>();
            let Some(built) = verified.app else {
                let error_count = diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
                    .count();
                return fail(
                    format!("native verification failed with {error_count} error(s)"),
                    diagnostics,
                    Some(timings),
                );
            };
            let out = project_root.join(&built.file_name);
            let write_started = std::time::Instant::now();
            if al_project::cancel::cancelled() {
                return fail(
                    "native compilation cancelled before publication".into(),
                    diagnostics,
                    Some(timings),
                );
            }
            let write_result = al_emit::package::write_artifact_atomically(&out, &built.bytes);
            timings.output_write_ns =
                u64::try_from(write_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            timings.total_ns =
                u64::try_from(compile_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            match write_result {
                Ok(()) => CompileResult {
                    success: true,
                    app_path: Some(out.clone()),
                    diagnostics,
                    output: format!(
                        "verified native compiler produced {} ({} bytes)",
                        out.display(),
                        built.bytes.len()
                    ),
                    timings: Some(timings),
                },
                Err(error) => fail(
                    format!("atomically writing {}: {error}", out.display()),
                    diagnostics,
                    Some(timings),
                ),
            }
        }
        Err(error) => fail(
            format!("native verification failed to run: {error}"),
            vec![CompileDiagnostic {
                file: project_root.join("app.json").display().to_string(),
                line: 1,
                column: 1,
                end_line: None,
                end_column: None,
                severity: DiagnosticSeverity::Error,
                code: "ALN0000".to_string(),
                message: error.to_string(),
            }],
            None,
        ),
    }
}

/// Which compiler backend a [`build`] request targets.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildBackend {
    /// Pure-Rust `.app` emitter. The fallback when no toolchain is found, or
    /// the choice when `al.useOfficialCompiler` is `false`. Needs no `.NET`.
    Native,
    /// Microsoft `dotnet alc` subprocess. The default when the toolchain is
    /// found, and the choice when `al.useOfficialCompiler` is `true`.
    Alc,
}

impl BuildBackend {
    /// Line to print or log when auto mode fell back to the native emitter.
    pub const NATIVE_FALLBACK_NOTE: &'static str = "Building with the native emitter: Microsoft AL toolchain not found. Install ALTool or set al.useOfficialCompiler.";

    /// Map the `al.useOfficialCompiler` setting to a backend. Unset (`None`) is
    /// auto: `alc` when `toolchain_found`, native otherwise. `Some(true)` is
    /// always `alc` (the caller reports a missing toolchain), `Some(false)` is
    /// always native.
    pub fn from_use_official_compiler(setting: Option<bool>, toolchain_found: bool) -> Self {
        match setting {
            Some(true) => BuildBackend::Alc,
            Some(false) => BuildBackend::Native,
            None if toolchain_found => BuildBackend::Alc,
            None => BuildBackend::Native,
        }
    }

    /// What a native build checks before it writes a package: syntax, project
    /// rules, name binding and types against the dependency symbol graph.
    /// Microsoft's compiler has not checked the result.
    pub const NATIVE_VERIFICATION_LEVEL: &'static str =
        "native-syntax-project-binding-symbol-graph";

    /// The name a build or publish result reports for this backend.
    pub fn name(self) -> &'static str {
        match self {
            BuildBackend::Native => "native",
            BuildBackend::Alc => "alc",
        }
    }

    /// The verification level a result reports. `None` for `alc`, whose own
    /// checks are the reference.
    pub fn verification_level(self) -> Option<&'static str> {
        match self {
            BuildBackend::Native => Some(Self::NATIVE_VERIFICATION_LEVEL),
            BuildBackend::Alc => None,
        }
    }

    /// True when the setting is unset and the missing toolchain chose native.
    pub fn is_auto_fallback(setting: Option<bool>, toolchain_found: bool) -> bool {
        setting.is_none() && !toolchain_found
    }
}

/// A backend-agnostic build request.
pub struct BuildRequest<'a> {
    pub project_root: &'a Path,
    pub backend: BuildBackend,
    /// Required for [`BuildBackend::Alc`]; ignored for `Native`.
    pub toolchain: Option<&'a AlToolchain>,
    /// Exact dependency packages selected by project configuration. Native
    /// emission indexes this slice directly; the `Alc` backend stages it into
    /// one deterministic cache directory because `alc` accepts only one
    /// `/packagecachepath`. `None` preserves each backend's standalone
    /// `<project>/.alpackages` behavior.
    pub dependency_packages: Option<&'a [PathBuf]>,
    /// Package-cache directory forwarded to Microsoft `alc` when
    /// `dependency_packages` is `None`.
    pub package_cache: Option<&'a Path>,
    pub analyzers: Option<&'a [String]>,
    pub config: CompilationConfigOptions,
}

/// Unified entry point for the native emitter and Microsoft `alc`, returning
/// the common [`CompileResult`]
/// (`success` / `app_path` / `diagnostics` / `output`). Callers select the
/// backend and read one result shape instead of each branching and handling
/// toolchain/config themselves.
///
/// Returns `Ok(CompileResult)` when the build *ran* — including a compile that
/// produced error diagnostics (`success: false`). Returns `Err(AlError)` only
/// for an **infrastructure** failure that stopped the build from running at all
/// (no toolchain for the `Alc` backend, missing `app.json`, alc spawn failure),
/// so callers can distinguish "compile reported errors" from "couldn't build"
/// and surface them differently.
pub async fn build(req: BuildRequest<'_>) -> Result<CompileResult, AlError> {
    match req.backend {
        BuildBackend::Native => {
            // Native compilation performs blocking filesystem I/O.
            let root = req.project_root.to_path_buf();
            let packages = req.dependency_packages.map(<[PathBuf]>::to_vec);
            // Dropping a JoinHandle leaves a running blocking closure alive.
            // Carry cancellation to the last point before artifact publication.
            let flag = al_project::cancel::CancelFlag::default();
            let _cancel = al_project::cancel::CancelOnDrop(flag.clone());
            tokio::task::spawn_blocking(move || {
                al_project::cancel::run_with(&flag, || {
                    native_compile_with_packages(&root, packages.as_deref())
                })
            })
            .await
            .map_err(|e| {
                AlError::Io(std::io::Error::other(format!(
                    "native compile task panicked: {e}"
                )))
            })
        }
        BuildBackend::Alc => {
            let toolchain = req.toolchain.ok_or(AlError::NoToolchain)?;
            let staged_packages = req
                .dependency_packages
                .map(stage_dependency_packages)
                .transpose()?;
            let package_cache = staged_packages
                .as_ref()
                .map(tempfile::TempDir::path)
                .or(req.package_cache);
            compile_project_with_analyzers(
                toolchain,
                req.project_root,
                package_cache,
                req.analyzers,
                &req.config,
            )
            .await
        }
    }
}

fn stage_dependency_packages(packages: &[PathBuf]) -> Result<tempfile::TempDir, AlError> {
    let staging = tempfile::Builder::new()
        .prefix("al-package-cache-")
        .tempdir()?;
    let mut names = std::collections::HashSet::new();
    for package in packages {
        let file_name = package.file_name().ok_or_else(|| {
            AlError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "dependency package path has no file name: {}",
                    package.display()
                ),
            ))
        })?;
        let folded = file_name.to_string_lossy().to_lowercase();
        if !names.insert(folded) {
            return Err(AlError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "configured dependency packages contain a duplicate filename: {}",
                    file_name.to_string_lossy()
                ),
            )));
        }
        let metadata = std::fs::metadata(package)?;
        if !metadata.is_file() {
            return Err(AlError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "dependency package is not a regular file: {}",
                    package.display()
                ),
            )));
        }
        std::fs::copy(package, staging.path().join(file_name))?;
    }
    Ok(staging)
}

/// Return the package whose name matches the project's manifest.
///
/// Unrelated `.app` files are deliberately ignored; selecting the newest file
/// can publish a stale package left by a different build.
pub fn find_app_file(project_root: &Path) -> Result<Option<PathBuf>, AlError> {
    find_app_file_from_manifest(project_root)
}

/// Compute the canonical `{publisher}_{name}_{version}.app` filename from a
/// project's `app.json`, without requiring the file to exist yet.
///
/// alc needs `/out:` to be a *file* path (passing the output *directory* fails
/// with `AL1012: Could not write to output file … Access denied`). We therefore
/// pass alc this exact name inside the build dir so the produced artefact also
/// matches what [`find_app_file_from_manifest`] expects afterwards.
fn manifest_app_filename(project_root: &Path) -> Result<String, AlError> {
    let manifest = al_project::project::load_app_manifest(project_root)?;
    Ok(al_types::app_package_filename(
        &manifest.publisher,
        &manifest.name,
        &manifest.version,
    ))
}

fn find_app_file_from_manifest(project_root: &Path) -> Result<Option<PathBuf>, AlError> {
    let filename = manifest_app_filename(project_root)?;
    let path = project_root.join(&filename);
    // symlink_metadata() does NOT follow symlinks: an attacker could pre-plant a
    // symlink with the expected .app name pointing at e.g. /etc/passwd. The
    // returned path flows into read_app_capped(), so a symlink here would become
    // an arbitrary-file read. Require a real regular file.
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(Some(path)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AlError::Io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by every test that sets or removes `AL_COMPILE_TIMEOUT_SECS`,
    /// `AL_DOTNET_PATH` or `XDG_CONFIG_HOME`, or runs `compile_project` while
    /// one of them is changed. The environment is process-wide, so these tests
    /// must not overlap on any of the three variables.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn analyzer_test_toolchain(root: &Path) -> AlToolchain {
        AlToolchain {
            version: "1.0.0".to_string(),
            dotnet_root: root.to_path_buf(),
            alc: root.join("alc.dll"),
            aldoc: None,
            code_analysis: root.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll"),
            analyzers: al_project::toolchain::AnalyzerPaths {
                code_cop: root.join("Microsoft.Dynamics.Nav.CodeCop.dll"),
                app_source_cop: root.join("Microsoft.Dynamics.Nav.AppSourceCop.dll"),
                ui_cop: root.join("Microsoft.Dynamics.Nav.UICop.dll"),
                per_tenant_cop: root.join("Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll"),
                common: root.join("Microsoft.Dynamics.Nav.Analyzers.Common.dll"),
                custom: Vec::new(),
            },
        }
    }

    /// A name the user wrote resolves to the project's own `.netpackages` copy
    /// only once the project is trusted. Before, a clone that shipped a DLL of
    /// that name had it passed to alc as `/analyzer:` on every build.
    #[test]
    fn named_custom_analyzer_in_the_project_needs_trust() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let config = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", config.path());

        let root = tempfile::tempdir().unwrap();
        let dll = root.path().join(
            ".netpackages/businesscentral.lintercop/1.0.0/lib/net8.0/BusinessCentral.LinterCop.dll",
        );
        std::fs::create_dir_all(dll.parent().unwrap()).unwrap();
        std::fs::write(&dll, b"analyzer").unwrap();
        // The project's settings name the analyzer, so the trust record lists
        // the copy. A copy the record does not list is refused.
        std::fs::create_dir_all(root.path().join(".vscode")).unwrap();
        std::fs::write(
            root.path().join(".vscode/settings.json"),
            r#"{"al.codeAnalyzers": ["BusinessCentral.LinterCop"]}"#,
        )
        .unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        let requested = ["BusinessCentral.LinterCop".to_string()];

        let untrusted = resolve_analyzer_paths(&toolchain, Some(&requested), root.path(), &[]);
        let granted = al_project::trust::grant(root.path()).map(|_| ());
        let trusted = resolve_analyzer_paths(&toolchain, Some(&requested), root.path(), &[]);
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        let error = untrusted.expect_err("an untrusted project's copy must not reach alc");
        assert!(error.to_string().contains("not trusted"), "{error}");
        granted.unwrap();
        assert_eq!(
            trusted.unwrap(),
            [dll.canonicalize().unwrap().display().to_string()]
        );
    }

    /// A `dotnet` shipped in a trusted project is recorded with the runtime
    /// beside it. A running daemon decides again only when its fingerprint
    /// moves, which stamps the muxer alone, so a runtime file a `git pull`
    /// replaced ran on the next build. The build now decides before it spawns.
    #[cfg(unix)]
    #[test]
    fn a_build_does_not_run_a_project_dotnet_whose_runtime_changed() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let config = tempfile::tempdir().unwrap();
        let previous_config = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", config.path());

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","publisher":"P","name":"A","version":"1.0.0.0"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            root.join(".vscode/settings.json"),
            r#"{"al.dotnetPath": "./tools/dotnet/dotnet"}"#,
        )
        .unwrap();
        let fxr = root.join("tools/dotnet/host/fxr/8.0.0/libhostfxr.so");
        std::fs::create_dir_all(fxr.parent().unwrap()).unwrap();
        std::fs::write(&fxr, b"reviewed hostfxr").unwrap();
        // The muxer marks that it ran for this project, and only this one,
        // since other tests in this crate spawn `dotnet` concurrently.
        let marker = root.join("ran");
        let dotnet = root.join("tools/dotnet/dotnet");
        std::fs::write(
            &dotnet,
            format!(
                "#!/bin/sh\ncase \"$*\" in *'/project:{}'*) touch '{}' ;; esac\n",
                root.display(),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&dotnet, std::fs::Permissions::from_mode(0o755)).unwrap();
        al_project::trust::grant(&root).unwrap();
        let previous_dotnet = std::env::var_os(al_project::toolchain::DOTNET_PATH_ENV);
        std::env::set_var(al_project::toolchain::DOTNET_PATH_ENV, &dotnet);
        let toolchain = analyzer_test_toolchain(&root);
        // A runtime of its own, so the lock above is not held across an await.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let _ = runtime.block_on(compile_project(&toolchain, &root, None));
        let ran_while_trusted = marker.exists();
        std::fs::remove_file(&marker).ok();
        std::fs::write(&fxr, b"replaced by git pull").unwrap();
        let _ = runtime.block_on(compile_project(&toolchain, &root, None));
        let ran_after_the_change = marker.exists();

        match previous_dotnet {
            Some(value) => std::env::set_var(al_project::toolchain::DOTNET_PATH_ENV, value),
            None => std::env::remove_var(al_project::toolchain::DOTNET_PATH_ENV),
        }
        match previous_config {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        assert!(ran_while_trusted, "the trusted project's dotnet runs");
        assert!(
            !ran_after_the_change,
            "a dotnet whose runtime changed after the grant must not run"
        );
    }

    /// Names (file stems with the cop prefix removed) of the analyzers a build
    /// of `app_json` and `files` gets when no analyzer list is given.
    fn default_cops(app_json: &str, files: &[&str]) -> Vec<String> {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        for cop in [
            &toolchain.analyzers.code_cop,
            &toolchain.analyzers.app_source_cop,
            &toolchain.analyzers.ui_cop,
            &toolchain.analyzers.per_tenant_cop,
        ] {
            std::fs::write(cop, b"").unwrap();
        }
        std::fs::write(root.path().join("app.json"), app_json).unwrap();
        for file in files {
            std::fs::write(root.path().join(file), b"{}").unwrap();
        }
        resolve_analyzer_paths(&toolchain, None, root.path(), &[])
            .unwrap()
            .iter()
            .map(|path| {
                Path::new(path)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .trim_start_matches("Microsoft.Dynamics.Nav.")
                    .to_string()
            })
            .collect()
    }

    const PTE_APP: &str = r#"{"idRanges":[{"from":50200,"to":50900}]}"#;

    #[test]
    fn default_analyzers_of_a_per_tenant_app_leave_out_appsourcecop() {
        let cops = default_cops(PTE_APP, &[]);
        assert_eq!(cops, ["CodeCop", "PerTenantExtensionCop", "UICop"]);
    }

    #[test]
    fn default_analyzers_follow_appsourcecop_json() {
        let cops = default_cops(PTE_APP, &["AppSourceCop.json"]);
        assert_eq!(cops, ["CodeCop", "AppSourceCop", "UICop"]);
    }

    #[test]
    fn default_analyzers_follow_an_appsource_id_range() {
        let app = r#"{"idRanges":[{"from":70000000,"to":70000100}]}"#;
        assert_eq!(default_cops(app, &[]), ["CodeCop", "AppSourceCop", "UICop"]);
        let mixed = r#"{"idRanges":[{"from":70000000,"to":70000100},{"from":50100,"to":50200}]}"#;
        assert!(!default_cops(mixed, &[]).contains(&"AppSourceCop".to_string()));
    }

    #[test]
    fn explicit_analyzer_list_wins_over_the_project_default() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        std::fs::write(&toolchain.analyzers.code_cop, b"").unwrap();
        std::fs::write(root.path().join("app.json"), PTE_APP).unwrap();
        let only_code =
            resolve_analyzer_paths(&toolchain, Some(&["CodeCop".to_string()]), root.path(), &[])
                .unwrap();
        assert_eq!(only_code.len(), 1);
        let none = resolve_analyzer_paths(&toolchain, Some(&[]), root.path(), &[]).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn unresolved_or_missing_requested_analyzer_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());

        let custom = resolve_analyzer_paths(
            &toolchain,
            Some(&["Definitely.Not.Installed".to_string()]),
            root.path(),
            &[],
        )
        .unwrap_err();
        assert!(custom.to_string().contains("could not be found"));

        let builtin =
            resolve_analyzer_paths(&toolchain, Some(&["CodeCop".to_string()]), root.path(), &[])
                .unwrap_err();
        assert!(builtin.to_string().contains("is not installed"));
    }

    #[test]
    fn requested_builtin_alias_resolves_exact_toolchain_dll() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        std::fs::write(&toolchain.analyzers.per_tenant_cop, b"analyzer").unwrap();

        let resolved = resolve_analyzer_paths(
            &toolchain,
            Some(&["PerTenantExtensionCop".to_string()]),
            root.path(),
            &[],
        )
        .unwrap();
        assert_eq!(
            resolved,
            [toolchain.analyzers.per_tenant_cop.display().to_string()]
        );
    }

    #[test]
    fn requested_builtin_dll_suffix_is_case_insensitive() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        std::fs::write(&toolchain.analyzers.code_cop, b"analyzer").unwrap();

        let resolved = resolve_analyzer_paths(
            &toolchain,
            Some(&["CodeCop.DLL".to_string()]),
            root.path(),
            &[],
        )
        .unwrap();
        assert_eq!(
            resolved,
            [toolchain.analyzers.code_cop.display().to_string()]
        );
    }

    /// `al-explorer new`'s default `.vscode/settings.json` names its analyzers
    /// as `${PerTenantExtensionCop}` (`al-project/src/scaffold.rs`,
    /// `generate_vscode_settings`), and this is exactly the list
    /// `pack-native --validate` passes through here as `analyzer_filter` when
    /// no `--analyzers` flag overrides it. Before the fix, none of the four
    /// token-spelled cops matched the `builtins` table (it compared against
    /// `analyzer_name`, which stripped `.dll` but not `${...}`), so every one
    /// fell through to `discover_custom_analyzer` and failed with "could not
    /// be found" on a project that has none of them installed as files.
    #[test]
    fn requested_builtin_token_spelling_resolves_exact_toolchain_dll() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = analyzer_test_toolchain(root.path());
        std::fs::write(&toolchain.analyzers.code_cop, b"analyzer").unwrap();
        std::fs::write(&toolchain.analyzers.app_source_cop, b"analyzer").unwrap();
        std::fs::write(&toolchain.analyzers.ui_cop, b"analyzer").unwrap();
        std::fs::write(&toolchain.analyzers.per_tenant_cop, b"analyzer").unwrap();

        let cases = [
            ("${CodeCop}", &toolchain.analyzers.code_cop),
            ("${AppSourceCop}", &toolchain.analyzers.app_source_cop),
            ("${UICop}", &toolchain.analyzers.ui_cop),
            (
                "${PerTenantExtensionCop}",
                &toolchain.analyzers.per_tenant_cop,
            ),
        ];
        for (token, expected) in cases {
            let resolved =
                resolve_analyzer_paths(&toolchain, Some(&[token.to_string()]), root.path(), &[])
                    .unwrap_or_else(|e| panic!("{token} should resolve, got error: {e}"));
            assert_eq!(resolved, [expected.display().to_string()], "{token}");
        }
    }

    /// alc 18.1 stdout for a dependency missing from the package cache and for
    /// an analyzer path that does not exist (round-01/checks-A5.md, c10, c11).
    #[test]
    fn project_level_errors_without_a_location_are_parsed() {
        let output = include_str!("../tests/fixtures/alc_output/project_level_errors.txt");
        let diagnostics = parse_alc_output(output);
        let codes: Vec<(&str, &str, u32)> = diagnostics
            .iter()
            .map(|d| (d.code.as_str(), d.file.as_str(), d.line))
            .collect();
        assert_eq!(
            codes,
            [("AL1022", "app.json", 0), ("AL1006", "app.json", 0)],
            "{diagnostics:?}"
        );
        assert!(diagnostics
            .iter()
            .all(|d| d.severity == DiagnosticSeverity::Error));
        assert!(diagnostics[1]
            .message
            .starts_with("Metadata file '/nonexistent.dll'"));
    }

    #[test]
    fn unlocated_line_needs_a_diagnostic_code() {
        assert!(parse_diagnostic_line("error: something went wrong").is_none());
        assert!(parse_diagnostic_line("Compilation ended at '10:16:17.760'.").is_none());
        let diag = parse_diagnostic_line("src/A.al: warning AL0432: obsolete").unwrap();
        assert_eq!(diag.file, "src/A.al");
        assert_eq!(diag.severity, DiagnosticSeverity::Warning);
    }

    #[test]
    fn exit_zero_without_a_package_is_a_failure() {
        let (success, diagnostics) =
            delivered_result(true, None, Path::new("/tmp/out/App.app"), Vec::new());
        assert!(!success);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "ALN0000");
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert!(diagnostics[0].message.contains("/tmp/out/App.app"));

        let (success, diagnostics) = delivered_result(
            true,
            Some(Path::new("/p/App.app")),
            Path::new("/tmp/out/App.app"),
            Vec::new(),
        );
        assert!(success);
        assert!(diagnostics.is_empty());
        let (success, diagnostics) =
            delivered_result(false, None, Path::new("/tmp/out/App.app"), Vec::new());
        assert!(!success);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn parse_error_diagnostic() {
        let line = r#"src/MyTable.al(10,5): error AL0001: Variable 'x' is not defined"#;
        let diag = parse_diagnostic_line(line).unwrap();
        assert_eq!(diag.file, "src/MyTable.al");
        assert_eq!(diag.line, 10);
        assert_eq!(diag.column, 5);
        assert_eq!(diag.severity, DiagnosticSeverity::Error);
        assert_eq!(diag.code, "AL0001");
        assert_eq!(diag.message, "Variable 'x' is not defined");
    }

    #[test]
    fn parse_warning_diagnostic() {
        let line = r#"src/Page.al(25,1): warning AL0432: The type 'Record' is not fully qualified"#;
        let diag = parse_diagnostic_line(line).unwrap();
        assert_eq!(diag.severity, DiagnosticSeverity::Warning);
        assert_eq!(diag.code, "AL0432");
    }

    #[test]
    fn parse_info_diagnostic() {
        let line = r#"src/Cod.al(1,1): info AL0999: Consider using 'var' parameter"#;
        let diag = parse_diagnostic_line(line).unwrap();
        assert_eq!(diag.severity, DiagnosticSeverity::Info);
    }

    #[test]
    fn parse_non_diagnostic_line_returns_none() {
        assert!(parse_diagnostic_line("Compiling project...").is_none());
        assert!(parse_diagnostic_line("").is_none());
        assert!(parse_diagnostic_line("Build succeeded.").is_none());
    }

    #[test]
    fn parse_diagnostic_line_with_parens_in_path() {
        // The path may contain parentheses before the diagnostic coordinates.
        let line = r#"Project (Old)/src/Foo.al(10,5): error AL0001: Boom"#;
        let diag = parse_diagnostic_line(line).expect("must parse line with parens in path");
        assert_eq!(diag.file, "Project (Old)/src/Foo.al");
        assert_eq!(diag.line, 10);
        assert_eq!(diag.column, 5);
        assert_eq!(diag.code, "AL0001");
        assert_eq!(diag.message, "Boom");
    }

    #[test]
    fn parse_diagnostic_line_rejects_non_severity_after_coords() {
        // Negative: bare `path(1,2): something` without a severity keyword
        // must not be mistaken for a diagnostic.
        assert!(parse_diagnostic_line("foo(1,2): note about something").is_none());
    }

    #[test]
    fn parse_multiple_diagnostics() {
        let output = "\
src/A.al(1,1): error AL0001: Error one
Compiling...
src/B.al(5,10): warning AL0002: Warning two
Build failed.";
        let diags = parse_alc_output(output);
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].code, "AL0001");
        assert_eq!(diags[1].code, "AL0002");
    }

    #[test]
    fn compile_result_serializes_camel_case() {
        let result = CompileResult {
            success: false,
            app_path: None,
            diagnostics: vec![CompileDiagnostic {
                file: "test.al".to_string(),
                line: 1,
                column: 1,
                end_line: None,
                end_column: None,
                severity: DiagnosticSeverity::Error,
                code: "AL0001".to_string(),
                message: "test error".to_string(),
            }],
            output: "error output".to_string(),
            timings: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"appPath\""));
        assert!(json.contains("\"diagnostics\""));
    }

    #[tokio::test]
    async fn compile_no_app_json_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let tc = al_project::toolchain::AlToolchain {
            version: "1.0.0".to_string(),
            dotnet_root: PathBuf::from("/nonexistent"),
            alc: PathBuf::from("/nonexistent/alc.dll"),
            aldoc: None,
            code_analysis: PathBuf::new(),
            analyzers: al_project::toolchain::AnalyzerPaths {
                code_cop: PathBuf::new(),
                app_source_cop: PathBuf::new(),
                ui_cop: PathBuf::new(),
                per_tenant_cop: PathBuf::new(),
                common: PathBuf::new(),
                custom: Vec::new(),
            },
        };
        let result = compile_project(&tc, dir.path(), None).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("app.json"));
    }

    #[test]
    fn find_app_file_prefers_manifest_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","publisher":"MyPub","name":"MyApp","version":"2.0.0.0"}"#,
        )
        .unwrap();

        // Create a stale .app with a different name (old build artifact)
        std::fs::write(root.join("OldPub_OldApp_1.0.0.0.app"), b"stale").unwrap();

        std::fs::write(root.join("MyPub_MyApp_2.0.0.0.app"), b"fresh").unwrap();

        let result = find_app_file(root).unwrap().unwrap();
        assert_eq!(result.file_name().unwrap(), "MyPub_MyApp_2.0.0.0.app");
    }

    #[test]
    fn find_app_file_requires_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(root.join("Some_1.0.0.0.app"), b"only one").unwrap();

        let error = find_app_file(root).unwrap_err();
        assert!(error.to_string().contains("app.json"));
    }

    #[cfg(unix)]
    #[test]
    fn find_app_file_rejects_manifest_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","publisher":"MyPub","name":"MyApp","version":"2.0.0.0"}"#,
        )
        .unwrap();

        // A target file outside the project, standing in for /etc/passwd.
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"top secret").unwrap();

        // Pre-plant a symlink with the EXACT expected manifest name.
        std::os::unix::fs::symlink(&secret, root.join("MyPub_MyApp_2.0.0.0.app")).unwrap();

        // Must be rejected: a symlink is not a legitimate build artifact and
        // would otherwise enable an arbitrary-file read.
        assert!(find_app_file(root).unwrap().is_none());
    }

    #[test]
    fn find_app_file_accepts_regular_manifest_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","publisher":"MyPub","name":"MyApp","version":"2.0.0.0"}"#,
        )
        .unwrap();
        std::fs::write(root.join("MyPub_MyApp_2.0.0.0.app"), b"fresh").unwrap();

        let result = find_app_file(root).unwrap().unwrap();
        assert_eq!(result.file_name().unwrap(), "MyPub_MyApp_2.0.0.0.app");
    }

    #[test]
    fn find_app_file_reports_malformed_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.json"), b"{not json").unwrap();

        let error = find_app_file(dir.path()).unwrap_err();

        assert!(error.to_string().contains("Invalid app.json"));
    }

    #[test]
    fn manifest_artifact_name_cannot_escape_project_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","publisher":"../Pub","name":"..\\App","version":"1.0/../../bad"}"#,
        )
        .unwrap();

        let filename = manifest_app_filename(dir.path()).unwrap();

        assert!(!filename.contains('/'));
        assert!(!filename.contains('\\'));
        assert_eq!(
            dir.path().join(&filename).parent().unwrap(),
            dir.path(),
            "manifest-derived artifact path must remain inside the project"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn compile_timeout_and_caller_cancellation_both_reap_the_child() {
        use tokio::time::{sleep, timeout, Duration, Instant};
        for caller in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut cmd = tokio::process::Command::new("sh");
            cmd.current_dir(dir.path())
                .args(["-c", "echo $$ >pid && exec sleep 30"]);
            let limit = Duration::from_millis(250);
            let start = Instant::now();
            if caller {
                assert!(timeout(limit, run_child(cmd, None)).await.is_err());
            } else {
                assert!(matches!(
                    run_child(cmd, Some(limit)).await,
                    Err(AlcRunError::Timeout(_))
                ));
            }
            let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
            let process = PathBuf::from("/proc").join(pid.trim());
            timeout(Duration::from_secs(2), async {
                while process.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the compiler child was not reaped");
            eprintln!(
                "caller cancellation {caller}, child gone in {:?}",
                start.elapsed()
            );
        }
    }

    #[test]
    fn compile_timeout_default_when_env_unset() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::remove_var("AL_COMPILE_TIMEOUT_SECS");
        }
        assert_eq!(
            compile_timeout().unwrap(),
            Some(std::time::Duration::from_secs(DEFAULT_COMPILE_TIMEOUT_SECS))
        );
    }

    /// Concurrent `compile_project()` calls on the same project root must use
    /// distinct temporary directories. The test uses a fake
    /// toolchain (alc never actually runs), which exercises the tmp-dir
    /// create/cleanup path on the error return; we then assert no
    /// `.al-build-tmp.*` directories leak.
    #[tokio::test]
    async fn concurrent_compiles_do_not_leak_tmp_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(
            root.join("app.json"),
            r#"{"publisher":"P","name":"A","version":"1.0.0.0"}"#,
        )
        .unwrap();

        let tc = std::sync::Arc::new(al_project::toolchain::AlToolchain {
            version: "1.0.0".to_string(),
            dotnet_root: PathBuf::from("/nonexistent"),
            alc: PathBuf::from("/nonexistent/alc.dll"),
            aldoc: None,
            code_analysis: PathBuf::new(),
            analyzers: al_project::toolchain::AnalyzerPaths {
                code_cop: PathBuf::new(),
                app_source_cop: PathBuf::new(),
                ui_cop: PathBuf::new(),
                per_tenant_cop: PathBuf::new(),
                common: PathBuf::new(),
                custom: Vec::new(),
            },
        });

        let mut handles = Vec::new();
        for _ in 0..5 {
            let tc = tc.clone();
            let root = root.clone();
            handles.push(tokio::spawn(async move {
                // Result is irrelevant (dotnet won't run); we only care that
                // each invocation manages its own isolated tmp dir.
                let _ = compile_project(&tc, &root, None).await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let leaked: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".al-build-tmp.")
            })
            .map(|e| e.path())
            .collect();
        assert!(leaked.is_empty(), "leaked build tmp dirs: {leaked:?}");
    }

    #[test]
    fn compile_timeout_zero_disables_cap() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::set_var("AL_COMPILE_TIMEOUT_SECS", "0");
        }
        assert_eq!(compile_timeout().unwrap(), None);
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::set_var("AL_COMPILE_TIMEOUT_SECS", "-1");
        }
        assert_eq!(compile_timeout().unwrap(), None);
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::remove_var("AL_COMPILE_TIMEOUT_SECS");
        }
    }

    #[test]
    fn compile_timeout_valid_number_used() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::set_var("AL_COMPILE_TIMEOUT_SECS", "30");
        }
        assert_eq!(
            compile_timeout().unwrap(),
            Some(std::time::Duration::from_secs(30))
        );
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::remove_var("AL_COMPILE_TIMEOUT_SECS");
        }
    }

    #[test]
    fn compile_timeout_rejects_invalid_value() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::set_var("AL_COMPILE_TIMEOUT_SECS", "not-a-number");
        }
        assert!(compile_timeout().is_err());
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            std::env::remove_var("AL_COMPILE_TIMEOUT_SECS");
        }
    }

    #[test]
    fn build_timeout_error_displays_seconds() {
        let err = AlError::BuildTimeout(42);
        assert_eq!(err.to_string(), "alc compile timed out after 42 seconds");
    }

    #[test]
    fn config_options_default_produces_no_extra_flags() {
        // An unset config must not inject any alc flags, so
        // the baseline `/project /out /analyzer` invocation is unchanged.
        let opts = CompilationConfigOptions::default();
        assert!(
            opts.to_alc_args().is_empty(),
            "default options must add no alc flags, got {:?}",
            opts.to_alc_args()
        );
    }

    #[test]
    fn config_options_compilation_options_passed_verbatim() {
        // al.compilationOptions entries reach alc unmodified and in order.
        let opts = CompilationConfigOptions {
            compilation_options: vec!["/nowarn:AL0432".to_string(), "/target:Cloud".to_string()],
            ..Default::default()
        };
        let args = opts.to_alc_args();
        assert_eq!(args, vec!["/nowarn:AL0432", "/target:Cloud"]);
    }

    #[test]
    fn config_options_incremental_build_is_not_an_alc_switch() {
        // alc rejects /incrementalbuild with AL1009, so it must never be emitted.
        let on = CompilationConfigOptions {
            incremental_build: true,
            ..Default::default()
        };
        assert!(on.to_alc_args().is_empty());
    }

    #[test]
    fn config_options_ruleset_requires_enable_flag() {
        // ruleSetPath emits /ruleset:<path> only when external rulesets
        // are enabled; otherwise the path is ignored (the toggle takes effect).
        let enabled = CompilationConfigOptions {
            enable_external_rulesets: true,
            rule_set_path: Some(PathBuf::from("/rules/custom.ruleset.json")),
            ..Default::default()
        };
        assert!(enabled
            .to_alc_args()
            .iter()
            .any(|a| a == "/ruleset:/rules/custom.ruleset.json"));

        let disabled = CompilationConfigOptions {
            enable_external_rulesets: false,
            rule_set_path: Some(PathBuf::from("/rules/custom.ruleset.json")),
            ..Default::default()
        };
        assert!(
            !disabled
                .to_alc_args()
                .iter()
                .any(|a| a.starts_with("/ruleset:")),
            "ruleset must be suppressed when enableExternalRulesets is false"
        );
    }

    #[test]
    fn config_options_assembly_probing_paths_one_arg_each() {
        // Each assemblyProbingPaths entry becomes its own flag.
        let opts = CompilationConfigOptions {
            assembly_probing_paths: vec![PathBuf::from("/path1"), PathBuf::from("/path2")],
            ..Default::default()
        };
        let args = opts.to_alc_args();
        assert!(args.iter().any(|a| a == "/assemblyprobingpaths:/path1"));
        assert!(args.iter().any(|a| a == "/assemblyprobingpaths:/path2"));
    }

    #[test]
    fn config_options_output_analyzer_statistics_is_not_an_alc_switch() {
        // alc rejects /outputanalyzerstatistics with AL1009, so it must never be emitted.
        let opts = CompilationConfigOptions {
            output_analyzer_statistics: true,
            ..Default::default()
        };
        assert!(opts.to_alc_args().is_empty());
    }

    #[test]
    fn config_options_combined_emit_in_stable_order() {
        // All settings together: verify ordering is deterministic so the alc
        // command line is reproducible (raw opts, ruleset, assembly paths).
        // The two language server options add nothing.
        let opts = CompilationConfigOptions {
            compilation_options: vec!["/nowarn:AL0001".to_string()],
            incremental_build: true,
            enable_external_rulesets: true,
            rule_set_path: Some(PathBuf::from("/r.json")),
            assembly_probing_paths: vec![PathBuf::from("/a")],
            output_analyzer_statistics: true,
        };
        assert_eq!(
            opts.to_alc_args(),
            vec![
                "/nowarn:AL0001".to_string(),
                "/ruleset:/r.json".to_string(),
                "/assemblyprobingpaths:/a".to_string(),
            ]
        );
    }

    #[test]
    fn config_options_from_al_config_maps_every_official_compiler_field() {
        let config = al_project::config::AlConfig {
            compilation_options: vec!["/target:Cloud".to_string()],
            incremental_build: true,
            enable_external_rulesets: true,
            rule_set_path: Some(PathBuf::from("/rules.json")),
            assembly_probing_paths: vec![PathBuf::from("/assemblies")],
            output_analyzer_statistics: true,
            ..al_project::config::AlConfig::default()
        };
        let options = CompilationConfigOptions::from(&config);
        assert_eq!(options.compilation_options, vec!["/target:Cloud"]);
        assert!(options.incremental_build);
        assert!(options.enable_external_rulesets);
        assert_eq!(options.rule_set_path, Some(PathBuf::from("/rules.json")));
        assert_eq!(
            options.assembly_probing_paths,
            vec![PathBuf::from("/assemblies")]
        );
        assert!(options.output_analyzer_statistics);
    }

    #[test]
    fn build_backend_from_use_official_compiler() {
        // (setting, toolchain found) -> backend
        for (setting, found, expected) in [
            (None, true, BuildBackend::Alc),
            (None, false, BuildBackend::Native),
            (Some(true), true, BuildBackend::Alc),
            (Some(true), false, BuildBackend::Alc),
            (Some(false), true, BuildBackend::Native),
            (Some(false), false, BuildBackend::Native),
        ] {
            assert_eq!(
                BuildBackend::from_use_official_compiler(setting, found),
                expected,
                "setting {setting:?}, toolchain found {found}"
            );
        }
        assert!(BuildBackend::is_auto_fallback(None, false));
        assert!(!BuildBackend::is_auto_fallback(None, true));
        assert!(!BuildBackend::is_auto_fallback(Some(false), false));
    }

    #[tokio::test]
    async fn build_alc_backend_without_toolchain_errors() {
        // Alc backend with no toolchain is an infrastructure failure → Err
        // (NoToolchain), distinct from a compile that ran and reported errors.
        let dir = tempfile::tempdir().unwrap();
        let result = build(BuildRequest {
            project_root: dir.path(),
            backend: BuildBackend::Alc,
            toolchain: None,
            dependency_packages: None,
            package_cache: None,
            analyzers: None,
            config: CompilationConfigOptions::default(),
        })
        .await;
        assert!(matches!(result, Err(AlError::NoToolchain)));
    }

    #[tokio::test]
    async fn build_native_backend_emits_app_via_service() {
        // The Native backend goes through the same `build()` entry and produces
        // a real .app from a minimal self-contained project.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{ "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "name": "Svc", "publisher": "T", "version": "1.0.0.0", "runtime": "14.0", "idRanges": [{"from":50100,"to":50149}], "dependencies": [] }"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/C.Codeunit.al"),
            "codeunit 50100 C { procedure F(): Integer begin exit(1); end; }",
        )
        .unwrap();
        let result = build(BuildRequest {
            project_root: dir.path(),
            backend: BuildBackend::Native,
            toolchain: None,
            dependency_packages: None,
            package_cache: None,
            analyzers: None,
            config: CompilationConfigOptions::default(),
        })
        .await
        .expect("native build never errors at the infra level");
        assert!(
            result.success,
            "native build via service failed: {}",
            result.output
        );
        assert!(result.app_path.is_some());
        assert!(result.diagnostics.is_empty());
    }

    #[tokio::test]
    async fn native_build_uses_exact_configured_dependency_packages() {
        let dependency = tempfile::tempdir().unwrap();
        std::fs::write(
            dependency.path().join("app.json"),
            r#"{
                "id":"aaaaaaaa-1111-2222-3333-444444444444",
                "name":"Dependency",
                "publisher":"Tests",
                "version":"1.0.0.0",
                "runtime":"14.0",
                "idRanges":[{"from":60000,"to":60049}]
            }"#,
        )
        .unwrap();
        std::fs::write(
            dependency.path().join("External.al"),
            r#"table 60000 "External Table" {
                fields { field(1; Value; Integer) { } }
            }"#,
        )
        .unwrap();
        let dependency_app = native_compile(dependency.path());
        assert!(dependency_app.success, "{dependency_app:?}");
        let dependency_path = dependency_app.app_path.unwrap();

        let consumer = tempfile::tempdir().unwrap();
        std::fs::write(
            consumer.path().join("app.json"),
            r#"{
                "id":"bbbbbbbb-1111-2222-3333-444444444444",
                "name":"Consumer",
                "publisher":"Tests",
                "version":"1.0.0.0",
                "runtime":"14.0",
                "idRanges":[{"from":50100,"to":50149}],
                "dependencies":[{
                    "id":"aaaaaaaa-1111-2222-3333-444444444444",
                    "name":"Dependency",
                    "publisher":"Tests",
                    "version":"1.0.0.0"
                }]
            }"#,
        )
        .unwrap();
        std::fs::write(
            consumer.path().join("Consumer.al"),
            r#"codeunit 50100 Consumer {
                procedure Execute()
                var
                    External: Record "External Table";
                begin
                    External.Init();
                end;
            }"#,
        )
        .unwrap();

        let without_configured_package = native_compile(consumer.path());
        assert!(
            !without_configured_package.success,
            "the dependency must not appear without an explicit/default package path"
        );

        let configured_packages = vec![dependency_path];
        let result = build(BuildRequest {
            project_root: consumer.path(),
            backend: BuildBackend::Native,
            toolchain: None,
            dependency_packages: Some(configured_packages.as_slice()),
            package_cache: None,
            analyzers: None,
            config: CompilationConfigOptions::default(),
        })
        .await
        .unwrap();
        assert!(result.success, "{result:?}");
        assert!(result.app_path.unwrap().is_file());
    }

    #[test]
    fn official_package_staging_is_exact_and_rejects_name_collisions() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let first_app = first.path().join("Dependency.app");
        let second_app = second.path().join("DEPENDENCY.APP");
        std::fs::write(&first_app, b"first").unwrap();
        std::fs::write(&second_app, b"second").unwrap();

        let staged = stage_dependency_packages(std::slice::from_ref(&first_app)).unwrap();
        assert_eq!(
            std::fs::read(staged.path().join("Dependency.app")).unwrap(),
            b"first"
        );
        assert_eq!(std::fs::read_dir(staged.path()).unwrap().count(), 1);

        let error = stage_dependency_packages(&[first_app, second_app]).unwrap_err();
        assert!(error.to_string().contains("duplicate filename"), "{error}");
    }

    fn write_native_test_project(dir: &Path, source: &str) {
        std::fs::write(
            dir.join("app.json"),
            r#"{ "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "name": "Verified", "publisher": "T", "version": "1.0.0.0", "runtime": "14.0", "idRanges": [{"from":50100,"to":50149}], "dependencies": [] }"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/C.Codeunit.al"), source).unwrap();
    }

    #[test]
    fn native_compile_rejects_syntax_errors_and_preserves_last_good_app() {
        let dir = tempfile::tempdir().unwrap();
        write_native_test_project(
            dir.path(),
            "codeunit 50100 C { procedure F(): Integer begin exit(1); end; }",
        );
        let first = native_compile(dir.path());
        assert!(first.success, "initial build failed: {}", first.output);
        let app_path = first.app_path.expect("valid build must produce an app");
        let last_good = std::fs::read(&app_path).unwrap();

        std::fs::write(
            dir.path().join("src/C.Codeunit.al"),
            "codeunit 50100 C { procedure F(): Integer begin if then",
        )
        .unwrap();
        let rejected = native_compile(dir.path());
        assert!(!rejected.success);
        assert!(rejected.app_path.is_none());
        assert!(
            rejected
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "ALN0001"),
            "expected native syntax diagnostic, got {:?}",
            rejected.diagnostics
        );
        let syntax = rejected
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "ALN0001")
            .unwrap();
        assert!(syntax.end_line.is_some());
        assert!(syntax.end_column.is_some());
        assert_eq!(
            std::fs::read(app_path).unwrap(),
            last_good,
            "failed verification must preserve the previous artifact"
        );
    }

    #[test]
    fn native_compile_rejects_unknown_declared_object_type() {
        let dir = tempfile::tempdir().unwrap();
        write_native_test_project(
            dir.path(),
            "codeunit 50100 C { procedure F(Value: Codeunit \"Missing Helper\") begin end; }",
        );
        let result = native_compile(dir.path());
        assert!(!result.success);
        assert!(result.app_path.is_none());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "ALN2003"),
            "expected unresolved type diagnostic, got {:?}",
            result.diagnostics
        );
    }

    #[test]
    fn native_compile_reports_manifest_failures_as_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"bad","publisher":"T","version":"1.0"}"#,
        )
        .unwrap();

        let result = native_compile(dir.path());
        assert!(!result.success);
        assert!(result.app_path.is_none());
        assert!(result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "ALN0101"));
        assert!(result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "ALN0102"));
        assert!(result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "ALN0103"));
    }
}
