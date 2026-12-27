use std::fmt::Write as _;
use std::process::ExitCode;

use serde_json::Value;

use super::super::XlfCommands;

use super::{
    absolutize_path, connect, connect_local, print_json, report_error, request_checked,
    run_command, run_command_with_exit, set_command_timeout, task_project_root, terminal_lines,
    terminal_text, text_field,
};

/// Print a build/package result in human-readable form and return the exit code.
///
/// Both `compile` and `package` return the same response shape:
/// `{ success, appPath?, diagnostics?, output?, backend?, backendNote?, validated? }`.
/// `backend`/`verificationLevel` distinguish verified-native builds from the
/// Microsoft `alc` path — see `al.useOfficialCompiler`.
fn print_build_result(result: &Value, json: bool) -> ExitCode {
    let success = result
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let backend = result.get("backend").and_then(|v| v.as_str());
    if json {
        print_json(result);
    } else {
        // Auto mode fell back to native because the toolchain is missing.
        if let Some(note) = result.get("backendNote").and_then(|v| v.as_str()) {
            eprintln!("{}", terminal_text(note));
        }
        if success {
            let label = match backend {
                Some("native") => "Native compilation succeeded (verified)",
                Some("alc") => "Compilation succeeded (Microsoft alc)",
                _ => "Compilation succeeded",
            };
            if let Some(path) = result.get("appPath").and_then(|v| v.as_str()) {
                println!("{label}: {}", terminal_text(path));
            } else {
                println!("{label}");
            }
        } else {
            eprintln!("Compilation failed");
        }
        let diags = result
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        eprint!("{}", build_diagnostics_text(diags));
        // when no structured diagnostics, show raw output
        if !success && diags.is_empty() {
            if let Some(output) = result.get("output").and_then(|v| v.as_str()) {
                if !output.trim().is_empty() {
                    eprintln!("{}", terminal_lines(output));
                }
            }
        }
    }
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The lines `compile` and `package` print for the daemon's diagnostics.
fn build_diagnostics_text(diags: &[Value]) -> String {
    let mut out = String::new();
    for d in diags {
        let severity = text_field(d, "severity", "error");
        let file = text_field(d, "file", "?");
        let line = d.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let col = d.get("column").and_then(|v| v.as_u64()).unwrap_or(0);
        let code = text_field(d, "code", "?");
        let msg = text_field(d, "message", "?");
        let _ = writeln!(out, "{file}:{line}:{col}: {severity} {code}: {msg}");
    }
    out
}

/// One compiler diagnostic as `file:line:column: severity code: message`.
fn diagnostic_line(
    file: &str,
    line: u32,
    column: u32,
    severity: &str,
    code: &str,
    message: &str,
) -> String {
    format!(
        "{}:{line}:{column}: {} {}: {}",
        terminal_text(file),
        terminal_text(severity),
        terminal_text(code),
        terminal_text(message)
    )
}

/// Real-project compiles can exceed the default 30s request deadline,
/// especially when the user opts into Microsoft's compiler. 10 minutes.
const BUILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

pub fn cmd_compile(project_dir: Option<&str>, json: bool) -> ExitCode {
    let mut client = match connect_local(project_dir) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    set_command_timeout(&mut client, BUILD_TIMEOUT);
    match request_checked(&mut client, "compile", None) {
        Ok(result) => print_build_result(&result, json),
        Err(e) => report_error(&e, json),
    }
}

/// Publish can compile a whole project and then upload it, so it needs both
/// the build deadline and the upload's.
const PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1200);

/// Compile the project and publish the `.app` to the BC dev API.
///
/// The daemon's `publish` method is the only publish path: it calls
/// `al_publish::publish`, which resolves the launch configuration, compiles,
/// and uploads (or RAD-deploys with `--incremental`).
pub fn cmd_publish(
    config: Option<&str>,
    incremental: bool,
    allow_unverified_native: bool,
    json: bool,
) -> ExitCode {
    let mut client = match connect(None) {
        Ok(client) => client,
        Err(error) => return report_error(&error, json),
    };
    set_command_timeout(&mut client, PUBLISH_TIMEOUT);
    let mut params = serde_json::json!({
        "incremental": incremental,
        "allowUnverifiedNative": allow_unverified_native,
    });
    if let Some(config) = config {
        params["config"] = serde_json::json!(config);
    }
    match request_checked(&mut client, "publish", Some(params)) {
        Ok(result) => {
            let success = result
                .get("success")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if json {
                print_json(&result);
            } else {
                print!("{}", publish_steps_text(&result));
                eprint!("{}", publish_diagnostics_text(&result));
            }
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => report_error(&error, json),
    }
}

/// The text `publish` prints: the server, the method and each phase.
fn publish_steps_text(result: &Value) -> String {
    let mut out = String::new();
    let server = text_field(result, "server", "?");
    let method = text_field(result, "method", "?");
    let compiler = text_field(result, "compiler", "?");
    let _ = writeln!(out, "Publish to {server} ({method}, compiler {compiler}):");
    for step in result
        .get("steps")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let phase = text_field(step, "phase", "?");
        let ok = step
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let message = text_field(step, "message", "");
        let mark = if ok { "[OK]" } else { "[!!]" };
        let _ = writeln!(out, "  {mark} {phase}: {message}");
    }
    out
}

/// The lines `publish` prints for the compiler's diagnostics.
fn publish_diagnostics_text(result: &Value) -> String {
    let mut out = String::new();
    for diagnostic in result
        .get("diagnostics")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let file = text_field(diagnostic, "file", "?");
        let line = diagnostic.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let code = text_field(diagnostic, "code", "?");
        let message = text_field(diagnostic, "message", "?");
        let _ = writeln!(out, "{file}:{line}: {code}: {message}");
    }
    out
}

pub fn cmd_package(json: bool) -> ExitCode {
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    set_command_timeout(&mut client, BUILD_TIMEOUT);
    match request_checked(&mut client, "package", None) {
        Ok(result) => print_build_result(&result, json),
        Err(e) => report_error(&e, json),
    }
}

/// Compiled app emission never contacts the daemon or reads project tool settings.
pub fn cmd_pack_compiled(
    project: Option<&std::path::Path>,
    out: Option<&std::path::Path>,
    require_bytecode: bool,
    json: bool,
) -> ExitCode {
    let fail = |code: &str, error: &str| {
        if json {
            print_json(&serde_json::json!({
                "success": false, "backend": "native-compiled", "code": code, "error": error,
            }));
        } else {
            eprintln!("Compiled app not written: {}", terminal_text(error));
        }
        ExitCode::FAILURE
    };
    let root = match project {
        Some(dir) => dir.to_owned(),
        None => match task_project_root() {
            Ok(dir) => dir,
            Err(_) => {
                return fail(
                    "invalidProject",
                    "Cannot select a single AL project. Use --project to select the app directory.",
                );
            }
        },
    };
    let package =
        match al_emit::runtime::build_runtime_package_with_options(&root, out, require_bytecode) {
            Ok(package) => package,
            Err(error) => return fail(error.code, &error.to_string()),
        };
    let mut disclosure = String::from(
        "Includes inspectable generated AL. Original AL files are excluded. Metadata remains visible and instructions can be reverse engineered.",
    );
    if package.typed_procedures > 0 {
        disclosure.push_str(" Typed routines can retain individual AL expressions.");
    }
    if json {
        // Keep implicit project paths out of CI logs.
        let path = out.unwrap_or_else(|| package.path.strip_prefix(&root).unwrap_or(&package.path));
        print_json(&serde_json::json!({
            "success": true, "backend": "native-compiled", "appId": package.app_id,
            "format": "standard-app", "sourceDisclosure": disclosure,
            "bytecodeProcedures": package.bytecode_procedures,
            "typedProcedures": package.typed_procedures,
            "version": package.version, "appPath": path.to_string_lossy(), "bytes": package.bytes,
        }));
    } else {
        println!("Standard app: {}", super::path_text(&package.path));
        let summary = format!(
            "Procedures and triggers: {} bytecode, {} typed.",
            package.bytecode_procedures, package.typed_procedures
        );
        println!("{}", terminal_text(&summary));
        println!("{}", terminal_text(&disclosure));
    }
    ExitCode::SUCCESS
}

/// Build a deployable `.app` natively (pure Rust, no Microsoft `alc`): extract
/// symbols, emit `SymbolReference.json`, and package the NAVX/ZIP. Writes to
/// `--out`, or `<project>/output/<publisher>_<name>_<version>.app`.
pub fn cmd_pack_native(
    project_dir: Option<&str>,
    out: Option<&str>,
    validate: bool,
    analyzers: Option<&str>,
    json: bool,
) -> ExitCode {
    let dir = match project_dir {
        Some(d) => std::path::PathBuf::from(d),
        None => match task_project_root() {
            Ok(dir) => dir,
            Err(error) => return report_error(&error, json),
        },
    };

    // Our native compiler identifies itself in the manifest's <Build>.
    let compiler_version = concat!("al-explorer/", env!("CARGO_PKG_VERSION"));
    let timestamp = al_emit::now_timestamp();
    // Evaluated once for the whole command, so the advisory prints once and
    // `--validate` compiles with the same settings.
    let settings = match al_project::trust::evaluate(&dir) {
        Ok(evaluated) => evaluated,
        Err(error) => {
            return report_error(&format!("cannot load AL project settings: {error}"), json);
        }
    };
    if let Some(advisory) = settings.decision.advisory() {
        eprintln!("{}", terminal_lines(&advisory));
    }
    let config = &settings.config;
    // Discover dependency packages independently of app.json parsing. The
    // native verifier owns the manifest contract and must be allowed to return
    // its structured ALN010x diagnostics for malformed manifests.
    let dependency_packages = match al_project::project::configured_symbol_packages(&dir, config) {
        Ok(selection) => selection.packages,
        Err(error) => {
            return report_error(
                &format!("cannot scan configured symbol package folders: {error}"),
                json,
            );
        }
    };

    let verified = match al_emit::build_verified_app_from_project_with_packages(
        &dir,
        compiler_version,
        &timestamp,
        Some(dependency_packages.as_slice()),
    ) {
        Ok(result) => result,
        Err(e) => return report_error(&format!("native pack failed: {e}"), json),
    };
    let mut timings = verified.timings;
    let diagnostic_values = verified
        .diagnostics
        .iter()
        .map(|diagnostic| {
            serde_json::to_value(diagnostic).expect("verification diagnostic serializes")
        })
        .collect::<Vec<_>>();
    let Some(built) = verified.app else {
        if json {
            print_json(&serde_json::json!({
                "success": false,
                "backend": "native",
                "validated": true,
                "verificationLevel": "native-syntax-project-binding",
                "diagnostics": diagnostic_values,
                "timings": timings,
            }));
        } else {
            eprintln!("Native verification failed");
            for diagnostic in &verified.diagnostics {
                eprintln!(
                    "{}",
                    diagnostic_line(
                        &diagnostic.file,
                        diagnostic.line,
                        diagnostic.column,
                        &format!("{:?}", diagnostic.severity),
                        diagnostic.code,
                        &diagnostic.message,
                    )
                );
            }
        }
        return ExitCode::FAILURE;
    };

    // Only start Microsoft's heavier compiler after the native gate passes.
    // This keeps syntax/project failures fast and makes `--validate` an
    // explicit compatibility oracle rather than the primary verifier.
    let comparison = if validate {
        match validate_with_alc(
            &dir,
            &settings,
            analyzers,
            dependency_packages.as_slice(),
            json,
        ) {
            Ok(microsoft) => Some(microsoft.and_then(|microsoft| {
                al_symbols::app_compare::compare_apps(&built.bytes, &microsoft)
                    .map_err(|error| error.to_string())
            })),
            Err(code) => return code,
        }
    } else {
        None
    };

    let out_path = match out {
        Some(o) => std::path::PathBuf::from(o),
        None => match implicit_output_dir(&dir) {
            Ok(output) => output.join(&built.file_name),
            Err(error) => return report_error(&error, json),
        },
    };
    let parent = out_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    if let Err(e) = std::fs::create_dir_all(parent) {
        return report_error(&format!("creating {}: {e}", parent.display()), json);
    }
    let write_started = std::time::Instant::now();
    let write_result = al_emit::package::write_artifact_atomically(&out_path, &built.bytes);
    timings.output_write_ns = u64::try_from(write_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    timings.total_ns = timings.total_ns.saturating_add(timings.output_write_ns);
    if let Err(e) = write_result {
        return report_error(
            &format!("atomically writing {}: {e}", out_path.display()),
            json,
        );
    }

    if json {
        print_json(&serde_json::json!({
            "success": true,
            "appPath": out_path.to_string_lossy(),
            "bytes": built.bytes.len(),
            "backend": "native",
            "validated": true,
            "verificationLevel": "native-syntax-project-binding",
            "microsoftSourceCompiled": validate,
            "microsoftPackageComparison": comparison.as_ref().map(comparison_json),
            "diagnostics": diagnostic_values,
            "timings": timings,
        }));
    } else {
        println!(
            "Verified native package written: {} ({} bytes)",
            terminal_text(&out_path.display().to_string()),
            built.bytes.len()
        );
        // Warnings give advice, and information names checks that could not
        // decide because a package is missing. Neither stops the build.
        for diagnostic in &verified.diagnostics {
            eprintln!(
                "{}",
                diagnostic_line(
                    &diagnostic.file,
                    diagnostic.line,
                    diagnostic.column,
                    &format!("{:?}", diagnostic.severity),
                    diagnostic.code,
                    &diagnostic.message,
                )
            );
        }
        if let Some(comparison) = &comparison {
            print_comparison(comparison);
        }
    }
    ExitCode::SUCCESS
}

/// The differences between the native package (left) and Microsoft's, or why
/// the packages were not compared.
type Comparison = Result<Vec<al_symbols::app_compare::PackageDifference>, String>;

fn comparison_json(comparison: &Comparison) -> serde_json::Value {
    match comparison {
        Ok(differences) => serde_json::json!({
            "compared": ["entries", "manifest", "symbols", "files"],
            "equal": differences.is_empty(),
            "differences": differences
                .iter()
                .map(|difference| serde_json::json!({
                    "part": difference.part,
                    "path": difference.path,
                    "native": difference.left,
                    "microsoft": difference.right,
                }))
                .collect::<Vec<_>>(),
        }),
        Err(reason) => serde_json::json!({ "compared": [], "equal": null, "error": reason }),
    }
}

/// The text output lists this many differences. `--json` lists them all.
const MAX_PRINTED_DIFFERENCES: usize = 20;

fn print_comparison(comparison: &Comparison) {
    let differences = match comparison {
        Ok(differences) if differences.is_empty() => {
            println!(
                "The entry names, manifest, symbol file and packed files equal Microsoft's package."
            );
            return;
        }
        Ok(differences) => differences,
        Err(reason) => {
            eprintln!(
                "The package was not compared with Microsoft's: {}",
                terminal_text(reason)
            );
            return;
        }
    };
    eprintln!(
        "The package differs from Microsoft's in {} place(s):",
        differences.len()
    );
    for difference in differences.iter().take(MAX_PRINTED_DIFFERENCES) {
        let side = |value: &Option<String>| match value {
            Some(value) => terminal_text(value),
            None => "(none)".to_string(),
        };
        eprintln!(
            "  {} {}: native {}, Microsoft {}",
            terminal_text(&format!("{:?}", difference.part)),
            terminal_text(&difference.path),
            side(&difference.left),
            side(&difference.right)
        );
    }
    if differences.len() > MAX_PRINTED_DIFFERENCES {
        eprintln!("  --json lists the other differences.");
    }
}

/// The package folder when no `--out` is given: `dir/output`, which must stay
/// inside the project. A repository can ship `output` as a symlink, so a link
/// is refused outright, and a real folder is refused when it resolves outside
/// `dir`.
fn implicit_output_dir(dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let output = dir.join("output");
    if std::fs::symlink_metadata(&output).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "output directory resolves outside the project: {}",
            output.display()
        ));
    }
    std::fs::create_dir_all(&output)
        .map_err(|error| format!("creating {}: {error}", output.display()))?;
    let root = dir
        .canonicalize()
        .map_err(|error| format!("resolving {}: {error}", dir.display()))?;
    let resolved = output
        .canonicalize()
        .map_err(|error| format!("resolving {}: {error}", output.display()))?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "output directory resolves outside the project: {}",
            resolved.display()
        ));
    }
    Ok(output)
}

/// Recursively copy a directory tree (used to validate in a throwaway copy so
/// alc's own `.app`/temp output never lands in the user's project).
///
/// On Unix a symbolic link is recreated in the copy, pointing at the link's
/// canonical target, and is not read through. alc then reads the same linked
/// tree it reads in the project, nothing outside the project is copied, and a
/// link cycle cannot recurse. A dangling link is skipped with a note on stderr.
///
/// Elsewhere linked folders are followed. `ancestors` holds the canonical paths
/// of the folders on the current descent, and a folder that resolves to one of
/// them is refused as a link cycle.
fn copy_dir(
    src: &std::path::Path,
    dst: &std::path::Path,
    ancestors: &mut Vec<std::path::PathBuf>,
) -> std::io::Result<()> {
    let canonical = std::fs::canonicalize(src)?;
    if ancestors.contains(&canonical) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("link cycle at {}", src.display()),
        ));
    }
    ancestors.push(canonical);
    let result = copy_entries(src, dst, ancestors);
    ancestors.pop();
    result
}

fn copy_entries(
    src: &std::path::Path,
    dst: &std::path::Path,
    ancestors: &mut Vec<std::path::PathBuf>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        copy_entry(&entry, &dst.join(&name), ancestors)?;
    }
    Ok(())
}

/// Copy one entry of a folder being copied. See [`copy_dir`] for links.
fn copy_entry(
    entry: &std::fs::DirEntry,
    to: &std::path::Path,
    ancestors: &mut Vec<std::path::PathBuf>,
) -> std::io::Result<()> {
    let from = entry.path();
    #[cfg(unix)]
    if entry.file_type()?.is_symlink() {
        return match std::fs::canonicalize(&from) {
            Ok(target) => std::os::unix::fs::symlink(target, to),
            Err(_) => {
                eprintln!(
                    "skipped dangling link {}",
                    terminal_text(&from.display().to_string())
                );
                Ok(())
            }
        };
    }
    if entry_is_dir(entry)? {
        copy_dir(&from, to, ancestors)
    } else {
        std::fs::copy(&from, to).map(|_| ())
    }
}

/// Whether `entry` is a directory, following a symbolic link to one. The
/// entry's own file type does not follow links, so a linked folder would
/// otherwise be copied as a single file.
fn entry_is_dir(entry: &std::fs::DirEntry) -> std::io::Result<bool> {
    let file_type = entry.file_type()?;
    if file_type.is_symlink() {
        return Ok(std::fs::metadata(entry.path())?.is_dir());
    }
    Ok(file_type.is_dir())
}

/// Create a private, per-invocation temp dir for `--validate`'s alc copy.
///
/// `tempfile::tempdir()` creates the directory with owner-only permissions and
/// a random name, unlike the previous predictable `al-pack-validate-{pid}`
/// path under the shared, world-readable `std::env::temp_dir()` — which
/// another local user could pre-create/symlink (a race) or read proprietary
/// AL source from, and which two runs from a pid-reusing wrapper could
/// collide on. The returned `TempDir` guard removes the directory
/// automatically when it drops (every `validate_with_alc` return path,
/// including early errors and unwinding), so no manual cleanup is needed.
fn create_validation_tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir()
}

/// Names files of the copy `--validate` compiles as files of the project. The
/// copy is gone when the user reads a diagnostic.
struct CopiedProject {
    /// The spellings of the copy's root, the one without links first.
    roots: Vec<std::path::PathBuf>,
    project: std::path::PathBuf,
}

impl CopiedProject {
    fn new(project: &std::path::Path, copy: &std::path::Path) -> Self {
        Self {
            roots: copy
                .canonicalize()
                .into_iter()
                .chain([copy.to_path_buf()])
                .collect(),
            project: std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf()),
        }
    }

    /// The file of the project for `file`, which alc names by its path in the
    /// copy or relative to it. A path outside the copy stays as it is.
    fn file(&self, file: &str) -> String {
        let path = std::path::Path::new(file);
        let relative = match path.is_absolute() {
            true => self
                .roots
                .iter()
                .find_map(|root| path.strip_prefix(root).ok()),
            false => Some(path),
        };
        match relative {
            Some(relative) => self.project.join(relative).display().to_string(),
            None => file.to_string(),
        }
    }

    /// `text` with the root of the copy replaced wherever a path names it.
    fn text(&self, text: &str) -> String {
        let project = self.project.display().to_string();
        let mut text = text.to_string();
        for root in &self.roots {
            let root = root.display().to_string();
            let mut replaced = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(at) = rest.find(&root) {
                let (before, after) = (&rest[..at], &rest[at + root.len()..]);
                replaced.push_str(before);
                // A longer name that starts with the root is another folder.
                let is_whole =
                    !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '-' | '_'));
                replaced.push_str(if is_whole { &project } else { &root });
                rest = after;
            }
            replaced.push_str(rest);
            text = replaced;
        }
        text
    }
}

/// The analyzers `--validate` asks alc to run: the `--analyzers` list when one
/// was given (empty entries dropped, so an empty value means none), otherwise
/// the project's `al.codeAnalyzers` as the trust gate left it.
fn validation_analyzers(requested: Option<&str>, project_setting: &[String]) -> Vec<String> {
    match requested {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
        None => project_setting.to_vec(),
    }
}

/// The analyzer entries `--validate` hands alc for the copy of `dir`.
///
/// Trust belongs to `dir`. The copy is a temporary directory no record names,
/// so each custom entry is resolved here, against `dir`, and the copy's build
/// gets its absolute path. An entry refused as untrusted is refused with `dir`
/// in the message, the folder the user can review and trust. A built-in stays
/// a name for the build to map to the toolchain, and an entry found nowhere is
/// left for the build to report.
fn validation_analyzer_entries(
    dir: &std::path::Path,
    requested: Option<&str>,
    config: &al_project::config::AlConfig,
) -> Result<Vec<String>, String> {
    let search =
        al_project::analyzers::CustomAnalyzerSearch::new(dir, &config.assembly_probing_paths);
    validation_analyzers(requested, &config.effective_code_analyzers(dir))
        .into_iter()
        .map(|entry| {
            if al_project::analyzers::is_builtin_analyzer(&entry) {
                return Ok(entry);
            }
            match search.resolve(&entry) {
                Ok(Some(path)) => Ok(path.display().to_string()),
                Ok(None) => Ok(entry),
                Err(error) => Err(error.to_string()),
            }
        })
        .collect()
}

/// Compile `dir` with the Microsoft AL compiler (alc) and, if it reports
/// errors (or no toolchain is available), return an exit code so the caller
/// refuses to emit. When validation passes, returns the bytes of the package
/// alc wrote, or why they could not be read. Runs in a temp copy of the project so alc's output never
/// pollutes the user's tree.
///
/// alc runs with the project's own analyzers and compilation settings, from
/// `settings`, the trust evaluation the caller read and reported for `dir`. It
/// used to get no analyzer list, which the build service reads as every
/// installed analyzer, so a project that plain alc compiles failed on cop
/// errors from analyzers it never enabled.
///
/// `dependency_packages` is the native half's list, so both halves compile
/// against the same symbol packages.
fn validate_with_alc(
    dir: &std::path::Path,
    settings: &al_project::trust::TrustEvaluation,
    analyzers: Option<&str>,
    dependency_packages: &[std::path::PathBuf],
    json: bool,
) -> Result<Result<Vec<u8>, String>, ExitCode> {
    // The copy has its own root, so alc would judge an `AL_DOTNET_PATH` that
    // names a file in `dir` as an ordinary host. Decide it against `dir`, then
    // drop the variable so the copy's build falls back to `dotnet`.
    let host = al_project::trust::enforce_dotnet_path_before_spawn(dir);
    if let Some(advisory) = &host.advisory {
        eprintln!("{}", terminal_lines(advisory));
        // SAFETY: this runs before the validation runtime is built, and no other
        // thread of this command reads the environment.
        unsafe { std::env::remove_var(al_project::toolchain::DOTNET_PATH_ENV) };
    }
    // An analyzer the untrusted repository ships is refused inside
    // `al_project::analyzers::discover_custom_analyzer`, which every compile
    // path shares. It runs here on the real folder, before the copy.
    let analyzers = match validation_analyzer_entries(dir, analyzers, &settings.config) {
        Ok(analyzers) => analyzers,
        Err(error) => return Err(report_error(&error, json)),
    };
    let toolchain = match al_project::toolchain::find_toolchain() {
        Ok(t) => t,
        Err(e) => {
            return Err(report_error(
                &format!(
                    "--validate requires the Microsoft AL toolchain (alc), which was not found: {e}. \
                     Set AL_TOOL_PATH to an extension's bin/<platform> dir or install ALTool."
                ),
                json,
            ));
        }
    };

    let tmp = match create_validation_tempdir() {
        Ok(t) => t,
        Err(e) => {
            return Err(report_error(
                &format!("creating validation temp dir: {e}"),
                json,
            ));
        }
    };
    let tmp_path = tmp.path();
    let copied = CopiedProject::new(dir, tmp_path);
    // Copy app.json + every source/.alpackages dir alc needs.
    if let Err(e) = (|| -> std::io::Result<()> {
        let mut ancestors = vec![std::fs::canonicalize(dir)?];
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            // Skip prior build outputs and git metadata to keep the copy lean.
            if name == "output"
                || name == ".git"
                || name.to_string_lossy().starts_with(".al-build-tmp")
            {
                continue;
            }
            copy_entry(&entry, &tmp_path.join(&name), &mut ancestors)?;
        }
        Ok(())
    })() {
        return Err(report_error(
            &format!("preparing validation copy: {e}"),
            json,
        ));
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return Err(report_error(&format!("starting async runtime: {e}"), json));
        }
    };
    let result = runtime.block_on(al_compile::build(al_compile::BuildRequest {
        project_root: tmp_path,
        backend: al_compile::BuildBackend::Alc,
        toolchain: Some(&toolchain),
        dependency_packages: Some(dependency_packages),
        package_cache: None,
        analyzers: Some(&analyzers),
        config: al_compile::CompilationConfigOptions::from(&settings.config),
    }));
    // `tmp` (the `TempDir` guard) is dropped — and the directory removed —
    // when this function returns, on every path below.

    let mut result = match result {
        Ok(r) => r,
        Err(e) => {
            return Err(report_error(
                &copied.text(&format!("alc validation failed to run: {e}")),
                json,
            ));
        }
    };

    for diagnostic in &mut result.diagnostics {
        diagnostic.file = copied.file(&diagnostic.file);
        diagnostic.message = copied.text(&diagnostic.message);
    }

    let errors = result
        .diagnostics
        .iter()
        .filter(|d| d.severity == al_compile::DiagnosticSeverity::Error)
        .count();

    if !json {
        for d in &result.diagnostics {
            let sev = format!("{:?}", d.severity).to_lowercase();
            eprintln!(
                "{}",
                diagnostic_line(&d.file, d.line, d.column, &sev, &d.code, &d.message)
            );
        }
    }

    if result.success && errors == 0 {
        if !json {
            eprintln!(
                "Validation passed (alc {}): no errors.",
                terminal_text(&toolchain.version)
            );
        }
        Ok(match &result.app_path {
            Some(path) => std::fs::read(path).map_err(|error| {
                format!("reading the package Microsoft's compiler wrote: {error}")
            }),
            None => Err("Microsoft's compiler reported no package".to_string()),
        })
    } else {
        if json {
            let diagnostics: Vec<_> = result
                .diagnostics
                .iter()
                .map(|diagnostic| {
                    serde_json::json!({
                        "file": diagnostic.file,
                        "line": diagnostic.line,
                        "column": diagnostic.column,
                        "severity": format!("{:?}", diagnostic.severity).to_lowercase(),
                        "code": diagnostic.code,
                        "message": diagnostic.message,
                    })
                })
                .collect();
            print_json(&serde_json::json!({
                "validated": true,
                "validationBackend": "alc",
                "success": false,
                "microsoftSourceCompiled": false,
                "errorCount": errors,
                "diagnostics": diagnostics,
            }));
        } else {
            eprintln!("Validation failed: {errors} error(s) — .app not written.");
        }
        Err(ExitCode::FAILURE)
    }
}

/// The `.g.xlf` path an `xlf.generate` response reports, if it wrote one.
pub(crate) fn xlf_generated_path(result: &serde_json::Value) -> Option<&str> {
    result
        .get("path")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

pub fn cmd_xlf(subcmd: &XlfCommands, json: bool) -> ExitCode {
    match subcmd {
        XlfCommands::Generate { project } => {
            // Resolve relative paths once in the caller. The daemon checks
            // the project parameter relative to the app it already loaded.
            let root = match project {
                Some(dir) => absolutize_path(dir),
                None => task_project_root().map(|dir| dir.to_string_lossy().into_owned()),
            };
            let root = match root {
                Ok(root) => root,
                Err(error) => return report_error(&error, json),
            };
            let params = serde_json::json!({ "project": root });
            // Writing no `.g.xlf` is a failed gate, not a success: the project
            // asked for a translation file and did not get one. `path` is null
            // when the daemon found nothing translatable.
            run_command_with_exit(
                "xlf.generate",
                Some(params),
                json,
                Some(&root),
                |result| {
                    let path = xlf_generated_path(result);
                    let units = result.get("units").and_then(|v| v.as_u64()).unwrap_or(0);
                    match path {
                        Some(path) => {
                            println!("Generated: {}  ({units} units)", terminal_text(path));
                        }
                        None => eprintln!(
                            "No translatable texts found. Add a translatable caption or label to the app."
                        ),
                    }
                },
                |result| {
                    if xlf_generated_path(result).is_some() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                },
            )
        }
        XlfCommands::Refresh { xlf, generated } => {
            let abs_xlf = canonicalize_xlf_path(xlf);
            let mut params = serde_json::json!({ "xlf": abs_xlf });
            if let Some(g) = generated {
                params["generated"] = serde_json::json!(canonicalize_xlf_path(g));
            }
            run_command("xlf.refresh", Some(params), json, None, |result| {
                let added = result
                    .get("added")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let changed = result
                    .get("changed")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let removed = result
                    .get("removed")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let preserved = result
                    .get("preserved")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                println!(
                    "Refresh complete: +{added} new, ~{changed} changed, -{removed} removed, {preserved} preserved"
                );
            })
        }
        XlfCommands::Untranslated { xlf } => {
            let abs_xlf = canonicalize_xlf_path(xlf);
            let params = serde_json::json!({ "xlf": abs_xlf });
            run_command("xlf.untranslated", Some(params), json, None, |result| {
                print!("{}", untranslated_text(result));
            })
        }
        XlfCommands::Suggest { xlf } => {
            let abs_xlf = canonicalize_xlf_path(xlf);
            let params = serde_json::json!({ "xlf": abs_xlf });
            run_command("xlf.suggest", Some(params), json, None, |result| {
                print!("{}", suggestions_text(result));
            })
        }
    }
}

/// The text `xlf untranslated` prints: the count and each unit's id and
/// source text.
fn untranslated_text(result: &Value) -> String {
    let mut out = String::new();
    let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
    let _ = writeln!(out, "{count} untranslated text(s):");
    for item in result
        .get("untranslated")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let id = text_field(item, "id", "");
        let src = text_field(item, "source", "");
        let _ = writeln!(out, "  [{id}] {src}");
    }
    out
}

/// The text `xlf suggest` prints: the count and each suggested translation.
fn suggestions_text(result: &Value) -> String {
    let mut out = String::new();
    let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
    let _ = writeln!(out, "{count} suggestion(s):");
    for s in result
        .get("suggestions")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let unit_id = text_field(s, "unit_id", "");
        let src = text_field(s, "source", "");
        let translation = text_field(s, "suggested_translation", "");
        let confidence = s.get("confidence").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let _ = writeln!(
            out,
            "  [{unit_id}] {src} → {translation}  (confidence: {confidence:.2})"
        );
    }
    out
}

fn canonicalize_xlf_path(path: &str) -> String {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        path.to_string()
    } else {
        std::env::current_dir()
            .ok()
            .map(|d| d.join(p).to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string())
    }
}

#[cfg(test)]
mod validation_tempdir_tests {
    use super::create_validation_tempdir;

    /// The old implementation derived the validation copy's path
    /// deterministically from the process id
    /// (`al-pack-validate-{pid}` under the shared `std::env::temp_dir()`),
    /// so two validations from the same process — or from a pid-reusing
    /// wrapper — landed on the exact same path. `tempfile::tempdir()` must
    /// produce a fresh, unpredictable directory on every call.
    #[test]
    fn two_calls_never_collide_on_the_same_process_id() {
        let a = create_validation_tempdir().expect("first tempdir must be created");
        let b = create_validation_tempdir().expect("second tempdir must be created");
        assert_ne!(
            a.path(),
            b.path(),
            "two validation temp dirs from the same process must not collide"
        );
        assert!(a.path().is_dir());
        assert!(b.path().is_dir());
    }

    #[test]
    fn path_does_not_match_the_old_predictable_pid_scheme() {
        let dir = create_validation_tempdir().expect("tempdir must be created");
        let pid_name = format!("al-pack-validate-{}", std::process::id());
        assert_ne!(
            dir.path().file_name().and_then(|n| n.to_str()),
            Some(pid_name.as_str()),
            "must not reproduce the old predictable pid-based directory name"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::validation_analyzers;

    fn project_setting() -> Vec<String> {
        vec!["CodeCop".to_string(), "UICop".to_string()]
    }

    #[test]
    fn validation_uses_the_project_setting_without_a_flag() {
        assert_eq!(
            validation_analyzers(None, &project_setting()),
            project_setting()
        );
    }

    #[test]
    fn an_explicit_list_replaces_the_project_setting() {
        assert_eq!(
            validation_analyzers(Some(" AppSourceCop , PerTenantCop,"), &project_setting()),
            vec!["AppSourceCop".to_string(), "PerTenantCop".to_string()]
        );
    }

    #[test]
    fn an_empty_value_runs_no_analyzer() {
        assert!(validation_analyzers(Some(""), &project_setting()).is_empty());
        assert!(validation_analyzers(Some(" , "), &project_setting()).is_empty());
    }
}

#[cfg(test)]
mod copied_project_tests {
    use super::CopiedProject;
    use std::path::Path;

    fn copied() -> (tempfile::TempDir, CopiedProject, String) {
        let copy = tempfile::tempdir().unwrap();
        let project = Path::new(std::path::MAIN_SEPARATOR_STR).join("My App");
        let copied = CopiedProject::new(&project, copy.path());
        let project = copied.project.display().to_string();
        (copy, copied, project)
    }

    #[test]
    fn only_files_of_the_copy_get_the_path_of_the_project() {
        let (copy, copied, project) = copied();
        let file = |path: &Path| copied.file(&path.display().to_string());
        let real = |name: &str| Path::new(&project).join(name).display().to_string();
        assert_eq!(
            file(&copy.path().join("sub folder/A.al")),
            real("sub folder/A.al")
        );
        assert_eq!(file(&copy.path().join("app.json")), real("app.json"));
        assert_eq!(file(Path::new("src/A.al")), real("src/A.al"));
        let beside = format!("{}2/A.al", copy.path().display());
        assert_eq!(copied.file(&beside), beside);
        let outside = Path::new(&project).with_file_name("packages");
        assert_eq!(file(&outside), outside.display().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_below_a_link_is_found_in_both_spellings() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().canonicalize().unwrap().join("real");
        std::fs::create_dir_all(real.join("copy")).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let copied = CopiedProject::new(Path::new("/app"), &link.join("copy"));
        for spelling in [real.join("copy/A.al"), link.join("copy/A.al")] {
            let spelling = spelling.display().to_string();
            assert_eq!(copied.file(&spelling), "/app/A.al");
            assert_eq!(copied.text(&format!("in '{spelling}'")), "in '/app/A.al'");
        }
    }

    #[test]
    fn a_message_names_the_project_and_keeps_other_folders() {
        let (copy, copied, project) = copied();
        let root = copy.path().display();
        assert_eq!(
            copied.text(&format!(
                "searched {root}, {root}/.alpackages and {root}-2/x."
            )),
            format!("searched {project}, {project}/.alpackages and {root}-2/x.")
        );
    }
}

#[cfg(test)]
mod validation_trust_tests {
    use super::{copy_dir, validation_analyzer_entries};
    use std::path::{Path, PathBuf};

    /// Point the trust store at a scratch directory for one test.
    struct ScratchConfig {
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl ScratchConfig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("XDG_CONFIG_HOME");
            // SAFETY: the tests that touch XDG_CONFIG_HOME run serially.
            unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
            Self {
                _dir: dir,
                previous,
            }
        }
    }

    impl Drop for ScratchConfig {
        fn drop(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                    None => std::env::remove_var("XDG_CONFIG_HOME"),
                }
            }
        }
    }

    /// A project that ships LinterCop in `.netpackages` and names it in its
    /// settings, so a trust record lists that copy.
    fn project_with_lintercop() -> (tempfile::TempDir, PathBuf) {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("app.json"), "{}").unwrap();
        std::fs::create_dir_all(project.path().join(".vscode")).unwrap();
        std::fs::write(
            project.path().join(".vscode/settings.json"),
            r#"{"al.codeAnalyzers": ["BusinessCentral.LinterCop"]}"#,
        )
        .unwrap();
        let dll = project
            .path()
            .join(".netpackages/businesscentral.lintercop/1.0.0/BusinessCentral.LinterCop.dll");
        std::fs::create_dir_all(dll.parent().unwrap()).unwrap();
        std::fs::write(&dll, b"analyzer").unwrap();
        let root = project.path().canonicalize().unwrap();
        (project, root)
    }

    /// What alc's build does with each entry in the copy.
    fn resolve_in_copy(entries: &[String], copy: &Path) -> Vec<PathBuf> {
        entries
            .iter()
            .filter(|entry| !al_project::analyzers::is_builtin_analyzer(entry))
            .map(|entry| {
                al_project::analyzers::discover_custom_analyzer(entry, copy, &[])
                    .unwrap_or_else(|error| panic!("{entry}: {error}"))
                    .unwrap_or_else(|| panic!("{entry} was not found"))
            })
            .collect()
    }

    /// `--validate` compiles a copy in a temporary directory, which no trust
    /// record names. Resolved there, a trusted project's own analyzer was
    /// refused as untrusted.
    #[test]
    #[serial_test::serial]
    fn a_trusted_project_s_own_analyzer_resolves_for_the_validation_copy() {
        let _config = ScratchConfig::new();
        let (project, root) = project_with_lintercop();
        al_project::trust::grant(project.path()).unwrap();
        let settings = al_project::trust::evaluate(project.path()).unwrap();
        let copy = tempfile::tempdir().unwrap();
        copy_dir(project.path(), copy.path(), &mut Vec::new()).unwrap();

        let entries = validation_analyzer_entries(
            project.path(),
            Some("${CodeCop},BusinessCentral.LinterCop"),
            &settings.config,
        )
        .unwrap();

        assert_eq!(entries[0], "${CodeCop}");
        for found in resolve_in_copy(&entries, copy.path()) {
            assert!(found.starts_with(&root), "{found:?} is not under {root:?}");
        }
    }

    /// The refusal names the folder the user can trust. The copy is deleted
    /// when the command returns.
    #[test]
    #[serial_test::serial]
    fn an_untrusted_project_s_refusal_names_the_real_folder() {
        let _config = ScratchConfig::new();
        let (project, _root) = project_with_lintercop();
        let settings = al_project::trust::evaluate(project.path()).unwrap();

        let error = validation_analyzer_entries(
            project.path(),
            Some("BusinessCentral.LinterCop"),
            &settings.config,
        )
        .expect_err("an untrusted project's analyzer is refused");

        // The folder as the user named it: canonical form differs on macOS
        // (/private/var) and Windows (8.3 short names).
        assert!(error.contains("not trusted"), "{error}");
        assert!(
            error.contains(&format!("--show {}", project.path().display())),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn copy_dir_recreates_a_directory_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("a.app"), b"app").unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join(".git")).unwrap();
        std::os::unix::fs::symlink(&real, src.join("pkgs")).unwrap();
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("dst");

        copy_dir(&src, &dst, &mut Vec::new()).unwrap();

        let link = dst.join("pkgs");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            real.canonicalize().unwrap()
        );
        assert_eq!(std::fs::read(link.join("a.app")).unwrap(), b"app");
        assert!(!dst.join(".git").exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_does_not_descend_into_a_link_to_the_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.al"), b"codeunit 1 A {}").unwrap();
        std::os::unix::fs::symlink("..", src.join("loop")).unwrap();
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("dst");

        copy_dir(&src, &dst, &mut Vec::new()).unwrap();

        let link = dst.join("loop");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            tmp.path().canonicalize().unwrap()
        );
        // Only the two entries of `src` were written. Nothing was copied
        // through the link, so no real `loop/loop` folder exists.
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 2);
        assert!(!tmp.path().join("loop").exists());
        assert_eq!(std::fs::read(dst.join("a.al")).unwrap(), b"codeunit 1 A {}");
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_recreates_a_file_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.json");
        std::fs::write(&real, b"{}").unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(&real, src.join("app.json")).unwrap();
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("dst");

        copy_dir(&src, &dst, &mut Vec::new()).unwrap();

        let link = dst.join("app.json");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            real.canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_link_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("missing"), src.join("gone")).unwrap();
        std::fs::write(src.join("a.al"), b"x").unwrap();
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("dst");

        copy_dir(&src, &dst, &mut Vec::new()).unwrap();

        assert!(std::fs::symlink_metadata(dst.join("gone")).is_err());
        assert!(dst.join("a.al").is_file());
    }
}

#[cfg(test)]
mod implicit_output_tests {
    use super::implicit_output_dir;

    #[test]
    fn implicit_output_dir_is_created_inside_the_project() {
        let project = tempfile::tempdir().unwrap();
        let output = implicit_output_dir(project.path()).unwrap();
        assert!(output.ends_with("output"), "{}", output.display());
        assert!(output.is_dir(), "{}", output.display());
    }

    #[cfg(unix)]
    #[test]
    fn implicit_output_symlink_is_refused() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("output")).unwrap();
        let error = implicit_output_dir(project.path()).unwrap_err();
        assert!(error.contains("outside the project"), "{error}");
    }
}

#[cfg(test)]
mod terminal_text_tests {
    use super::{
        build_diagnostics_text, diagnostic_line, publish_diagnostics_text, publish_steps_text,
        suggestions_text, untranslated_text,
    };

    const COLOURED: &str = "Bad\u{1b}[31m Name\u{1b}[0m";
    const TITLE: &str = "Sec7 Caller\u{1b}]0;pwned\u{7}";
    const CLEAR: &str = "Sec7 Tests\u{1b}[2J";

    fn assert_escaped(text: &str) {
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert!(text.contains(r"Sec7 Tests\u{1b}[2J"), "got: {text}");
    }

    #[test]
    fn compile_diagnostics_print_file_names_and_messages_escaped() {
        let diags = [serde_json::json!({
            "severity": "error", "file": format!("src/{CLEAR}.Codeunit.al"),
            "line": 3, "column": 5, "code": "AL0118", "message": TITLE
        })];
        let text = build_diagnostics_text(&diags);
        assert_escaped(&text);
        assert_eq!(
            text,
            "src/Sec7 Tests\\u{1b}[2J.Codeunit.al:3:5: error AL0118: \
             Sec7 Caller\\u{1b}]0;pwned\\u{7}\n"
        );

        let line = diagnostic_line(CLEAR, 3, 5, "Error", "AL0118", COLOURED);
        assert_escaped(&line);
        assert_eq!(
            line,
            "Sec7 Tests\\u{1b}[2J:3:5: Error AL0118: Bad\\u{1b}[31m Name\\u{1b}[0m"
        );
    }

    #[test]
    fn publish_phases_and_diagnostics_print_escaped() {
        let result = serde_json::json!({
            "server": CLEAR, "method": "dev",
            "steps": [{"phase": COLOURED, "success": false, "message": TITLE}],
            "diagnostics": [{"file": CLEAR, "line": 7, "code": "AL0001", "message": TITLE}]
        });
        let text = publish_steps_text(&result);
        assert_escaped(&text);
        assert!(
            text.contains(r"  [!!] Bad\u{1b}[31m Name\u{1b}[0m: Sec7 Caller\u{1b}]0;pwned\u{7}"),
            "got: {text}"
        );
        assert_escaped(&publish_diagnostics_text(&result));
    }

    #[test]
    fn xlf_units_print_escaped() {
        let result = serde_json::json!({
            "count": 1,
            "untranslated": [{"id": COLOURED, "source": CLEAR}],
            "suggestions": [{
                "unit_id": COLOURED, "source": CLEAR,
                "suggested_translation": TITLE, "confidence": 0.5
            }]
        });
        assert_escaped(&untranslated_text(&result));
        assert_escaped(&suggestions_text(&result));
    }
}
