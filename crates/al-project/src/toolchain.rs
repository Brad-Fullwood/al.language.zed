//! AL toolchain discovery, validation, and diagnostics.
//!
//! Provides command construction, installation discovery, and validation for
//! Microsoft's AL toolchain.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::errors::DiscoveryError;
use crate::project::home_dir;

/// Overrides the `dotnet` host used to run Microsoft's AL tools.
pub const DOTNET_PATH_ENV: &str = "AL_DOTNET_PATH";

/// The `dotnet` host `AL_DOTNET_PATH` names, or `dotnet` from `PATH`. A caller
/// that spawns for a project takes the program from
/// [`crate::trust::enforce_dotnet_path_before_spawn`] instead.
pub fn dotnet_program() -> OsString {
    std::env::var_os(DOTNET_PATH_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("dotnet"))
}

/// Build a `dotnet <alc.dll> …` command for invoking the AL toolchain
/// (compiler `alc.dll`, the native debugger, DAP editor services).
///
/// Microsoft ships `alc.dll` (and friends) as **net8.0** apps. A user may only
/// have a NEWER major .NET runtime installed (e.g. .NET 10), in which case the
/// host refuses to start with "You must install or update .NET to run this
/// application … Framework 'Microsoft.NETCore.App', version '8.0.0' not found"
/// and AL compilation / debugging fails. Setting `DOTNET_ROLL_FORWARD=Major`
/// tells the .NET host to roll forward onto the next available major, so the
/// net8.0 tool runs on .NET 10+. (Same fix as the bridge's csproj RollForward,
/// but applied to Microsoft's binaries we cannot edit — via the environment.)
///
/// `dotnet_command()` returns a `std::process::Command`. `dotnet_command_async`
/// is the tokio equivalent. Both seed the first arg with the `alc` dll path and
/// spawn the `program` the caller passes. Callers get that program from
/// [`crate::trust::enforce_dotnet_path_before_spawn`] (`DotnetHost::program`),
/// which uses `$AL_DOTNET_PATH` (see [`DOTNET_PATH_ENV`]) only when the trust
/// check allows it.
pub fn dotnet_command(program: &std::ffi::OsStr, alc: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.arg(alc);
    cmd.env("DOTNET_ROLL_FORWARD", "Major");
    cmd
}

/// Path to `altool.dll` — the ALTool CLI assembly (v17+) that hosts the
/// `launchlspserver` / `launchmcpserver` commands.
///
/// The assembly is installed beside `alc.dll`; older toolchains do not include
/// it and return `None`.
pub fn find_altool(toolchain: &AlToolchain) -> Option<std::path::PathBuf> {
    let altool = toolchain.alc.with_file_name("altool.dll");
    altool.is_file().then_some(altool)
}

/// Compose the command that launches Microsoft's official AL Language
/// Server (`altool launchlspserver`, ALTool v17+). Used by
/// `al-lsp --official-lsp` to delegate the whole stdio LSP session to the
/// official server.
///
/// `altool` is an ASP.NET Core app and additionally requires the
/// Microsoft.AspNetCore.App shared framework at runtime (the dotnet host
/// reports a precise error if it's missing).
pub fn official_lsp_command(
    program: &std::ffi::OsStr,
    altool: &Path,
    extra_args: &[String],
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env("DOTNET_ROLL_FORWARD", "Major");
    cmd.arg(altool);
    cmd.arg("launchlspserver");
    cmd.args(extra_args);
    cmd
}

/// Async counterpart of [`dotnet_command`], spawning `program`.
pub fn dotnet_command_async(program: &std::ffi::OsStr, alc: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg(alc);
    cmd.env("DOTNET_ROLL_FORWARD", "Major");
    cmd
}

#[derive(Debug, Clone)]
pub struct AlToolchain {
    pub alc: PathBuf,
    pub aldoc: Option<PathBuf>,
    pub code_analysis: PathBuf,
    pub analyzers: AnalyzerPaths,
    pub dotnet_root: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct AnalyzerPaths {
    pub code_cop: PathBuf,
    pub app_source_cop: PathBuf,
    pub ui_cop: PathBuf,
    pub per_tenant_cop: PathBuf,
    pub common: PathBuf,
    /// Custom analyzer DLL paths (e.g. BusinessCentral.LinterCop.dll).
    /// Populated from `al.codeAnalyzers` entries that are absolute DLL paths.
    pub custom: Vec<PathBuf>,
}

const ALC_DLL: &str = "alc.dll";
const ALDOC_DLL: &str = "aldoc.dll";
const CODE_ANALYSIS_DLL: &str = "Microsoft.Dynamics.Nav.CodeAnalysis.dll";

const ANALYZER_DLLS: [(&str, &str); 5] = [
    ("code_cop", "Microsoft.Dynamics.Nav.CodeCop.dll"),
    ("app_source_cop", "Microsoft.Dynamics.Nav.AppSourceCop.dll"),
    ("ui_cop", "Microsoft.Dynamics.Nav.UICop.dll"),
    (
        "per_tenant_cop",
        "Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll",
    ),
    ("common", "Microsoft.Dynamics.Nav.Analyzers.Common.dll"),
];

const DOTNET_TOOL_PACKAGE_PREFIX: &str = "microsoft.dynamics.businesscentral.development.tools";

pub const INSTALL_CMD: &str =
    "dotnet tool install --global Microsoft.Dynamics.BusinessCentral.Development.Tools";

/// Discover the AL toolchain (ALTool installation).
///
/// Search order:
/// 1. `$AL_TOOL_PATH` environment variable
/// 2. Known dotnet tool store roots:
///    - `~/.dotnet/tools/.store/`
///    - `~/.local/bin/.store/` (user-local install)
///    - `~/.local/share/dotnet/tools/.store/`
/// 3. The `PATH` entries, for `alc`, then `al` (Microsoft wrapper) with
///    sibling `.store/` probe. An entry inside the working directory is
///    skipped, see [`find_toolchain_for`].
pub fn find_toolchain() -> Result<AlToolchain, DiscoveryError> {
    find_toolchain_for(None)
}

/// [`find_toolchain`] for the project at `project_root`.
///
/// The `PATH` step resolves `alc` and `al` in code and runs no program. It
/// skips an empty or relative entry, which names a folder under the working
/// directory, and a toolchain that lies inside `project_root`, or inside the
/// working directory when there is no project. Such a folder is the
/// repository's, and the bridge loads its CodeAnalysis DLL before any trust
/// check. `AL_TOOL_PATH` and the dotnet tool stores under the home folder are
/// the user's and are not checked.
pub fn find_toolchain_for(project_root: Option<&Path>) -> Result<AlToolchain, DiscoveryError> {
    if let Ok(tool_path) = std::env::var("AL_TOOL_PATH") {
        if tool_path.trim().is_empty() {
            return Err(DiscoveryError::InvalidToolchainPath {
                path: PathBuf::from(tool_path),
                message: "the environment variable is empty".to_string(),
            });
        }
        let dir = PathBuf::from(&tool_path);
        let metadata =
            std::fs::metadata(&dir).map_err(|source| DiscoveryError::ToolchainDirectory {
                path: dir.clone(),
                source,
            })?;
        if !metadata.is_dir() {
            return Err(DiscoveryError::InvalidToolchainPath {
                path: dir,
                message: "path is not a directory".to_string(),
            });
        }
        if dir.join(ALC_DLL).is_file() {
            return build_toolchain(&dir);
        }
        if let Some(tc) = search_dir_recursive(&dir)? {
            return Ok(tc);
        }
        return Err(DiscoveryError::InvalidToolchainPath {
            path: dir,
            message: "no complete AL toolchain was found below this directory".to_string(),
        });
    }

    if let Some(home) = home_dir() {
        for rel in [
            ".dotnet/tools/.store",
            ".local/bin/.store",
            ".local/share/dotnet/tools/.store",
        ] {
            let store = home.join(rel);
            match std::fs::metadata(&store) {
                Ok(metadata) if metadata.is_dir() => {
                    if let Some(tc) = search_dotnet_tool_store(&store)? {
                        return Ok(tc);
                    }
                }
                Ok(_) => {
                    return Err(DiscoveryError::InvalidToolchainPath {
                        path: store,
                        message: "known tool-store path is not a directory".to_string(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(DiscoveryError::ToolchainDirectory {
                        path: store,
                        source,
                    });
                }
            }
        }
    }

    let working_dir = std::env::current_dir().ok();
    let guard = project_root.or(working_dir.as_deref());
    let path = std::env::var_os("PATH");
    if let Some(tc) = search_system_path(path.as_deref(), guard)? {
        return Ok(tc);
    }

    Err(DiscoveryError::AlToolNotInstalled {
        install_cmd: INSTALL_CMD.to_string(),
    })
}

fn build_toolchain(dir: &Path) -> Result<AlToolchain, DiscoveryError> {
    let alc = dir.join(ALC_DLL);
    if !alc.is_file() {
        return Err(DiscoveryError::AlToolNotInstalled {
            install_cmd: INSTALL_CMD.to_string(),
        });
    }

    let aldoc = {
        let p = dir.join(ALDOC_DLL);
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    };

    let code_analysis = dir.join(CODE_ANALYSIS_DLL);
    if !code_analysis.is_file() {
        return Err(DiscoveryError::AlToolNotInstalled {
            install_cmd: format!(
                "{INSTALL_CMD} (found alc.dll but missing {CODE_ANALYSIS_DLL} in {})",
                dir.display()
            ),
        });
    }

    let analyzers = find_analyzers(dir);
    let version = extract_version_from_path(dir)
        .map(str::to_owned)
        .or_else(|| al_semantic::toolchain::discover_extension_version(&code_analysis))
        .unwrap_or_else(|| "unknown".to_owned());

    Ok(AlToolchain {
        alc,
        aldoc,
        code_analysis,
        analyzers,
        dotnet_root: dir.to_path_buf(),
        version,
    })
}

fn find_analyzers(dir: &Path) -> AnalyzerPaths {
    let find_dll = |name: &str| -> PathBuf {
        let p = dir.join(name);
        if p.is_file() {
            return p;
        }
        for subdir in &["Analyzers", "analyzers"] {
            let p = dir.join(subdir).join(name);
            if p.is_file() {
                return p;
            }
        }
        dir.join(name)
    };

    AnalyzerPaths {
        code_cop: find_dll(ANALYZER_DLLS[0].1),
        app_source_cop: find_dll(ANALYZER_DLLS[1].1),
        ui_cop: find_dll(ANALYZER_DLLS[2].1),
        per_tenant_cop: find_dll(ANALYZER_DLLS[3].1),
        common: find_dll(ANALYZER_DLLS[4].1),
        custom: Vec::new(),
    }
}

fn extract_version_from_path(dir: &Path) -> Option<&str> {
    // A bare dotnet version or an extension folder ending in that version.
    dir.iter()
        .rev()
        .filter_map(|s| s.to_str())
        .find_map(|part| {
            let version = part.rsplit('-').next()?;
            (version.contains('.')
                && version
                    .split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())))
            .then_some(version)
        })
}

fn search_dotnet_tool_store(store: &Path) -> Result<Option<AlToolchain>, DiscoveryError> {
    let entries =
        std::fs::read_dir(store).map_err(|source| DiscoveryError::ToolchainDirectory {
            path: store.to_path_buf(),
            source,
        })?;

    let mut package_dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| DiscoveryError::ToolchainDirectory {
            path: store.to_path_buf(),
            source,
        })?;
        if entry
            .file_name()
            .to_string_lossy()
            .to_lowercase()
            .starts_with(DOTNET_TOOL_PACKAGE_PREFIX)
        {
            package_dirs.push(entry.path());
        }
    }

    // Plain lexicographic descending order chooses `…tools.9.x` over
    // `…tools.17.x` ("9" > "1" as strings). Compare digit runs numerically so
    // the newest package directory wins.
    package_dirs.sort_by(|a, b| {
        natural_key(&b.file_name().unwrap_or_default().to_string_lossy())
            .cmp(&natural_key(
                &a.file_name().unwrap_or_default().to_string_lossy(),
            ))
            .then_with(|| b.cmp(a))
    });

    // Tolerate a failing package directory: an incomplete/unreadable AL package
    // (a half-finished `dotnet tool` install, a truncated payload) must not
    // abort the scan and hide a complete toolchain in a later, older package
    // directory. Errors are logged and the walk continues; the first success
    // still wins immediately.
    for pkg_dir in package_dirs {
        match search_dir_recursive(&pkg_dir) {
            Ok(Some(tc)) => return Ok(Some(tc)),
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    path = %pkg_dir.display(),
                    %error,
                    "skipping unusable dotnet tool-store package directory"
                );
            }
        }
    }

    Ok(None)
}

/// Natural-order sort key: digit runs compare numerically, text runs
/// case-insensitively; numbers order before text at the same position.
fn natural_key(name: &str) -> Vec<NaturalPiece> {
    let lower = name.to_lowercase();
    let mut pieces = Vec::new();
    let mut chars = lower.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut value: u128 = 0;
            while let Some(&digit) = chars.peek() {
                let Some(d) = digit.to_digit(10) else { break };
                value = value.saturating_mul(10).saturating_add(u128::from(d));
                chars.next();
            }
            pieces.push(NaturalPiece::Number(value));
        } else {
            let mut text = String::new();
            while let Some(&other) = chars.peek() {
                if other.is_ascii_digit() {
                    break;
                }
                text.push(other);
                chars.next();
            }
            pieces.push(NaturalPiece::Text(text));
        }
    }
    pieces
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NaturalPiece {
    Number(u128),
    Text(String),
}

/// Rank a candidate toolchain directory by the dotted numeric version in its
/// path. Versioned candidates outrank version-less ones; higher versions win.
fn toolchain_version_rank(dir: &Path) -> (bool, Vec<u64>) {
    let Some(version) = extract_version_from_path(dir) else {
        return (false, Vec::new());
    };
    let parts: Option<Vec<u64>> = version.split('.').map(|part| part.parse().ok()).collect();
    match parts {
        Some(parts) if !parts.is_empty() => (true, parts),
        _ => (false, Vec::new()),
    }
}

/// Target framework of the semantic bridge (`crates/al-semantic/bridge`). A
/// toolchain built for a newer framework needs a runtime the bridge's host
/// does not load.
const BRIDGE_TARGET_FRAMEWORK: &str = "net8.0";

/// Whether a toolchain directory is the build for [`BRIDGE_TARGET_FRAMEWORK`],
/// as in `tools/net8.0/any`.
fn targets_bridge_framework(dir: &Path) -> bool {
    dir.components()
        .any(|component| component.as_os_str() == BRIDGE_TARGET_FRAMEWORK)
}

fn search_dir_recursive(root: &Path) -> Result<Option<AlToolchain>, DiscoveryError> {
    // Collect every directory below `root` that holds an `alc.dll`, then pick
    // the newest by path-embedded version. Returning the first hit of an
    // unordered directory walk made the selected toolchain depend on
    // filesystem enumeration order when several versions are installed.
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if root.join(ALC_DLL).is_file() {
        candidates.push(root.to_path_buf());
    }

    // Tool stores are user-writable, so canonical paths must remain below the
    // requested root. If the root cannot be canonicalized, do not traverse it
    // without the containment check.
    let canonical_root =
        std::fs::canonicalize(root).map_err(|source| DiscoveryError::ToolchainDirectory {
            path: root.to_path_buf(),
            source,
        })?;

    let mut visited = std::collections::HashSet::new();
    visited.insert(canonical_root.clone());
    // Only a failure to read `root` itself aborts the search. Deeper down, a
    // dangling symlink (routine in a dotnet tool store after a version is
    // removed) or a directory the user cannot read would otherwise hide every
    // toolchain under that root.
    let mut queue = vec![root.to_path_buf()];
    let mut root_visited = false;
    while let Some(dir) = queue.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(source) if !root_visited => {
                return Err(DiscoveryError::ToolchainDirectory {
                    path: dir.clone(),
                    source,
                });
            }
            Err(source) => {
                tracing::debug!(path = %dir.display(), %source, "skipping unreadable toolchain directory");
                continue;
            }
        };
        root_visited = true;
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() || file_type.is_symlink() {
                // `is_dir()` follows symlinks, so validate the canonical path
                // before descending. A symlink with no target fails here.
                let Ok(canon) = std::fs::canonicalize(&path) else {
                    tracing::debug!(path = %path.display(), "skipping toolchain path that cannot be resolved");
                    continue;
                };
                if !canon.starts_with(&canonical_root) || !canon.is_dir() {
                    continue;
                }
                if !visited.insert(canon) {
                    continue;
                }
                if path.join(ALC_DLL).is_file() {
                    candidates.push(path.clone());
                }
                queue.push(path);
            }
        }
    }

    // Newest version first; version-less candidates last. Within a version,
    // the build for the framework the semantic bridge runs on, then path order
    // as the deterministic tiebreak.
    candidates.sort_by(|a, b| {
        toolchain_version_rank(b)
            .cmp(&toolchain_version_rank(a))
            .then_with(|| targets_bridge_framework(b).cmp(&targets_bridge_framework(a)))
            .then_with(|| a.cmp(b))
    });

    let mut first_error: Option<DiscoveryError> = None;
    for candidate in candidates {
        match build_toolchain(&candidate) {
            Ok(toolchain) => return Ok(Some(toolchain)),
            Err(error) => {
                tracing::debug!(
                    path = %candidate.display(),
                    %error,
                    "skipping incomplete toolchain candidate"
                );
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn search_system_path(
    path: Option<&std::ffi::OsStr>,
    guard: Option<&Path>,
) -> Result<Option<AlToolchain>, DiscoveryError> {
    if let Some(tc) = search_path_for("alc", path, guard)? {
        return Ok(Some(tc));
    }
    // Microsoft's dotnet-tool wrapper installs as `al`, not `alc`. When found,
    // its parent directory typically holds a sibling `.store/` containing the
    // actual `alc.dll` package payload.
    search_path_for("al", path, guard)
}

/// The toolchain beside the first `cmd_name` in the `path` entries, as `which`
/// finds it, skipping what [`find_toolchain_for`] skips.
fn search_path_for(
    cmd_name: &str,
    path: Option<&std::ffi::OsStr>,
    guard: Option<&Path>,
) -> Result<Option<AlToolchain>, DiscoveryError> {
    let Some(path) = path else {
        return Ok(None);
    };
    for dir in std::env::split_paths(path) {
        // `where` on Windows searched the working directory first, and an
        // empty or `.` entry names it on every platform.
        if !dir.is_absolute() {
            continue;
        }
        let Some(cmd_path) = command_in(&dir, cmd_name) else {
            continue;
        };
        if guard.is_some_and(|root| crate::trust::names_a_project_file(&dir, root)) {
            tracing::warn!(
                command = %cmd_path.display(),
                "toolchain: skipping an AL compiler inside the project or the working directory"
            );
            continue;
        }
        match toolchain_beside(&dir)? {
            Some(tc) if toolchain_inside(&tc, guard) => {
                tracing::warn!(
                    command = %cmd_path.display(),
                    "toolchain: skipping an AL toolchain that leads into the project or the working directory"
                );
            }
            found => return Ok(found),
        }
    }
    Ok(None)
}

/// `dir/cmd_name` when it is a program file: executable on Unix, with one of
/// the `PATHEXT` extensions on Windows.
fn command_in(dir: &Path, cmd_name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        extensions
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| dir.join(format!("{cmd_name}{extension}")))
            .find(|candidate| candidate.is_file())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let candidate = dir.join(cmd_name);
        let metadata = std::fs::metadata(&candidate).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    }
}

/// The toolchain in `dir`, in its sibling `.store/`, or below it.
fn toolchain_beside(dir: &Path) -> Result<Option<AlToolchain>, DiscoveryError> {
    if dir.join(ALC_DLL).is_file() {
        return build_toolchain(dir).map(Some);
    }

    // Wrapper script (`al`) lives in e.g. `~/.local/bin/`; the dotnet tool
    // payload is under `<dir>/.store/<package>/<version>/.../tools/net8.0/any`.
    let sibling_store = dir.join(".store");
    if sibling_store.is_dir() {
        if let Some(tc) = search_dotnet_tool_store(&sibling_store)? {
            return Ok(Some(tc));
        }
    }

    search_dir_recursive(dir)
}

/// Whether the compiler or the CodeAnalysis DLL of `tc` lies inside `guard`,
/// as a link in a folder outside it can lead there.
fn toolchain_inside(tc: &AlToolchain, guard: Option<&Path>) -> bool {
    guard.is_some_and(|root| {
        [&tc.alc, &tc.code_analysis]
            .iter()
            .any(|path| crate::trust::names_a_project_file(path, root))
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolchainValidation {
    pub alc_exists: bool,
    pub code_analysis_exists: bool,
    pub aldoc_exists: bool,
    pub analyzers_found: u32,
    pub analyzers_total: u32,
    pub version: String,
    pub issues: Vec<String>,
}

impl ToolchainValidation {
    pub fn is_healthy(&self) -> bool {
        self.alc_exists && self.code_analysis_exists && self.issues.is_empty()
    }
}

pub fn validate_toolchain(tc: &AlToolchain) -> ToolchainValidation {
    let mut issues = Vec::new();
    let alc_exists = tc.alc.is_file();
    if !alc_exists {
        issues.push(format!("alc not found at {}", tc.alc.display()));
    }

    let code_analysis_exists = tc.code_analysis.is_file();
    if !code_analysis_exists {
        issues.push(format!(
            "CodeAnalysis.dll not found at {}",
            tc.code_analysis.display()
        ));
    }

    let aldoc_exists = tc.aldoc.as_ref().is_some_and(|p| p.is_file());

    let analyzer_paths = [
        &tc.analyzers.code_cop,
        &tc.analyzers.app_source_cop,
        &tc.analyzers.ui_cop,
        &tc.analyzers.per_tenant_cop,
        &tc.analyzers.common,
    ];
    let analyzers_found = analyzer_paths.iter().filter(|p| p.is_file()).count() as u32;
    let analyzers_total = analyzer_paths.len() as u32;

    ToolchainValidation {
        alc_exists,
        code_analysis_exists,
        aldoc_exists,
        analyzers_found,
        analyzers_total,
        version: tc.version.clone(),
        issues,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn dotnet_command_sets_roll_forward_and_alc_arg() {
        let alc = std::path::Path::new("/some/tools/net8.0/any/alc.dll");
        let cmd = dotnet_command(std::ffi::OsStr::new("dotnet"), alc);
        assert_eq!(cmd.get_program(), "dotnet");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.first().map(String::as_str),
            Some("/some/tools/net8.0/any/alc.dll")
        );
        let rf = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("DOTNET_ROLL_FORWARD"))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(rf.as_deref(), Some("Major"));
    }

    /// The official LSP must run under dotnet with major-version roll-forward.
    #[test]
    fn official_lsp_command_composes_launchlspserver_invocation() {
        let _g = DotnetEnvGuard::set(None);
        let dir = tempfile::TempDir::new().unwrap();
        let tc = fake_toolchain(dir.path());
        // find_altool requires the sibling altool.dll (v17+); absent → None.
        assert!(find_altool(&tc).is_none(), "no altool.dll yet");
        std::fs::write(dir.path().join("altool.dll"), b"").unwrap();
        let altool = find_altool(&tc).expect("altool.dll sibling discovered");
        let extra = vec!["/x/proj".to_string()];
        let cmd = official_lsp_command(std::ffi::OsStr::new("dotnet"), &altool, &extra);
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("dotnet"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], altool.display().to_string());
        assert_eq!(args[1], "launchlspserver");
        assert_eq!(args[2], "/x/proj");
        let rf = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("DOTNET_ROLL_FORWARD"))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(rf.as_deref(), Some("Major"));
    }

    #[test]
    fn dotnet_command_async_sets_roll_forward() {
        let _g = DotnetEnvGuard::set(None);
        let alc = std::path::Path::new("/x/alc.dll");
        let cmd = dotnet_command_async(std::ffi::OsStr::new("dotnet"), alc);
        let std_cmd = cmd.as_std();
        let rf = std_cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("DOTNET_ROLL_FORWARD"))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(rf.as_deref(), Some("Major"));
    }

    fn fake_toolchain(dir: &std::path::Path) -> AlToolchain {
        AlToolchain {
            alc: dir.join("alc.dll"),
            aldoc: Some(dir.join("aldoc.dll")),
            code_analysis: dir.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll"),
            analyzers: AnalyzerPaths {
                code_cop: dir.join("Microsoft.Dynamics.Nav.CodeCop.dll"),
                app_source_cop: dir.join("Microsoft.Dynamics.Nav.AppSourceCop.dll"),
                ui_cop: dir.join("Microsoft.Dynamics.Nav.UICop.dll"),
                per_tenant_cop: dir.join("Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll"),
                common: dir.join("Microsoft.Dynamics.Nav.Analyzers.Common.dll"),
                custom: Vec::new(),
            },
            dotnet_root: dir.to_path_buf(),
            version: "26.0.12345.0".to_string(),
        }
    }

    #[test]
    fn validate_toolchain_all_present() {
        let dir = std::env::temp_dir().join("al-tc-test-valid");
        std::fs::create_dir_all(&dir).unwrap();

        let tc = fake_toolchain(&dir);
        std::fs::write(&tc.alc, b"").unwrap();
        std::fs::write(&tc.code_analysis, b"").unwrap();
        std::fs::write(tc.aldoc.as_ref().unwrap(), b"").unwrap();
        std::fs::write(&tc.analyzers.code_cop, b"").unwrap();
        std::fs::write(&tc.analyzers.app_source_cop, b"").unwrap();
        std::fs::write(&tc.analyzers.ui_cop, b"").unwrap();
        std::fs::write(&tc.analyzers.per_tenant_cop, b"").unwrap();
        std::fs::write(&tc.analyzers.common, b"").unwrap();

        let result = validate_toolchain(&tc);
        assert!(result.is_healthy());
        assert!(result.alc_exists);
        assert!(result.code_analysis_exists);
        assert!(result.aldoc_exists);
        assert_eq!(result.analyzers_found, 5);
        assert!(result.issues.is_empty());
        assert_eq!(result.version, "26.0.12345.0");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_toolchain_missing_alc() {
        let dir = std::env::temp_dir().join("al-tc-test-missing");
        std::fs::create_dir_all(&dir).unwrap();

        let tc = fake_toolchain(&dir);
        // Don't create alc.dll — leave it missing
        std::fs::write(&tc.code_analysis, b"").unwrap();

        let result = validate_toolchain(&tc);
        assert!(!result.is_healthy());
        assert!(!result.alc_exists);
        assert!(result.code_analysis_exists);
        assert_eq!(result.issues.len(), 1);
        assert!(result.issues[0].contains("alc"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_toolchain_nonexistent_dir() {
        let tc = fake_toolchain(&PathBuf::from("/nonexistent/toolchain/path"));

        let result = validate_toolchain(&tc);
        assert!(!result.is_healthy());
        assert!(!result.alc_exists);
        assert!(!result.code_analysis_exists);
        assert!(!result.aldoc_exists);
        assert_eq!(result.analyzers_found, 0);
        assert_eq!(result.issues.len(), 2); // alc + code_analysis
    }

    /// Build a minimal tools/net8.0/any layout under the given store with
    /// the Microsoft package prefix; returns the leaf tools dir.
    fn make_fake_dotnet_tool_store(store: &std::path::Path, version: &str) -> PathBuf {
        let leaf = store
            .join(format!("{DOTNET_TOOL_PACKAGE_PREFIX}/{version}/microsoft.dynamics.businesscentral.development.tools/{version}/tools/net8.0/any"));
        std::fs::create_dir_all(&leaf).unwrap();
        for f in [
            ALC_DLL,
            ALDOC_DLL,
            CODE_ANALYSIS_DLL,
            "Microsoft.Dynamics.Nav.CodeCop.dll",
            "Microsoft.Dynamics.Nav.AppSourceCop.dll",
            "Microsoft.Dynamics.Nav.UICop.dll",
            "Microsoft.Dynamics.Nav.PerTenantExtensionCop.dll",
            "Microsoft.Dynamics.Nav.Analyzers.Common.dll",
        ] {
            std::fs::write(leaf.join(f), b"").unwrap();
        }
        leaf
    }

    #[test]
    fn version_is_read_from_an_extension_directory_name() {
        let dir = Path::new("/home/u/.cursor/extensions/ms-dynamics-smb.al-18.1.2842859/bin");
        assert_eq!(extract_version_from_path(dir), Some("18.1.2842859"));
        let tool = Path::new("/store/pkg/18.0.43.1464/tools/net8.0/any");
        assert_eq!(extract_version_from_path(tool), Some("18.0.43.1464"));
        assert_eq!(extract_version_from_path(Path::new("/opt/al/bin")), None);
    }

    #[test]
    fn versionless_compiler_uses_the_al_extension_manifest_at_both_bin_depths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("extension");
        let bin = root.join("bin");
        write_minimal_toolchain(&bin);
        write_minimal_toolchain(&bin.join("linux"));
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"al","publisher":"ms-dynamics-smb","version":"18.1.2842859"}"#,
        )
        .unwrap();
        for dir in [bin.clone(), bin.join("linux")] {
            assert_eq!(build_toolchain(&dir).unwrap().version, "18.1.2842859");
        }
    }

    #[test]
    fn versionless_dotnet_tool_uses_its_own_package_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tools/net8.0/any");
        write_minimal_toolchain(&dir);
        let id = "Microsoft.Dynamics.BusinessCentral.Development.Tools";
        let manifest = tmp.path().join(format!("{id}.nuspec"));
        std::fs::write(
            &manifest,
            format!("\u{feff}<package><metadata><id>{id}</id><version>18.1.43.24897</version></metadata></package>"),
        )
        .unwrap();
        assert_eq!(build_toolchain(&dir).unwrap().version, "18.1.43.24897");
        std::fs::write(
            manifest,
            "<package><metadata><id>Other</id><version>18.1.43.24897</version></metadata></package>",
        )
        .unwrap();
        assert_eq!(build_toolchain(&dir).unwrap().version, "unknown");
    }

    #[test]
    fn versionless_standalone_compiler_checks_the_active_dotnet_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_minimal_toolchain(dir);
        let deps = dir.join("alc.deps.json");
        let mut manifest = serde_json::json!({
            "runtimeTarget": {"name": "net8"},
            "targets": {
                "net9": {"alc/20.0.0.0": {"runtime": {"alc.dll": {}}}},
                "net8": {
                    "alc/18.1.43.24897": {"runtime": {"alc.dll": {}}},
                    "Microsoft.Dynamics.Nav.CodeAnalysis/1.0.0": {
                        "runtime": {"Microsoft.Dynamics.Nav.CodeAnalysis.dll": {"fileVersion": "18.1.43.24897"}}
                    }
                }
            }
        });
        std::fs::write(&deps, manifest.to_string()).unwrap();
        assert_eq!(build_toolchain(dir).unwrap().version, "18.1.43.24897");
        let target = &mut manifest["targets"]["net8"];
        target["Microsoft.Dynamics.Nav.CodeAnalysis/1.0.0"]["runtime"]
            ["Microsoft.Dynamics.Nav.CodeAnalysis.dll"]["fileVersion"] = "18.1.43.24898".into();
        std::fs::write(&deps, manifest.to_string()).unwrap();
        assert_eq!(build_toolchain(dir).unwrap().version, "unknown");
        std::fs::write(&deps, "{").unwrap();
        assert_eq!(build_toolchain(dir).unwrap().version, "unknown");
    }

    #[test]
    fn search_dotnet_tool_store_finds_user_local_install() {
        // User-local dotnet tools live below ~/.local/bin/.store.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".local/bin/.store");
        std::fs::create_dir_all(&store).unwrap();
        let leaf = make_fake_dotnet_tool_store(&store, "17.0.34.45391");

        let tc = search_dotnet_tool_store(&store)
            .expect("tool-store search failed")
            .expect("toolchain not found in user-local store");
        assert_eq!(tc.alc, leaf.join(ALC_DLL));
        assert!(tc.code_analysis.is_file());
    }

    #[test]
    fn search_dotnet_tool_store_missing_package_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".store");
        std::fs::create_dir_all(&store).unwrap();
        // Intentionally do not create any package directory.
        assert!(search_dotnet_tool_store(&store)
            .expect("tool-store search failed")
            .is_none());
    }

    #[test]
    fn search_dotnet_tool_store_ignores_unrelated_packages() {
        // A neighbouring (non-AL) dotnet tool must not confuse discovery.
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".store");
        std::fs::create_dir_all(&store).unwrap();
        let other = store.join("some.other.dotnet.tool/1.0.0/tools/net8.0/any");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(ALC_DLL), b"").unwrap();
        let leaf = make_fake_dotnet_tool_store(&store, "17.0.34.45391");

        let tc = search_dotnet_tool_store(&store)
            .expect("tool-store search failed")
            .expect("expected AL package");
        assert_eq!(tc.alc, leaf.join(ALC_DLL));
    }

    /// A package directory whose recursive scan fails (an `alc.dll` without
    /// the companion `code_analysis.dll` — a half-finished install) must not
    /// abort the whole tool-store walk: the complete toolchain in the next
    /// package directory still has to be found.
    #[test]
    fn search_dotnet_tool_store_skips_failing_package_dir_for_a_later_complete_one() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".store");
        std::fs::create_dir_all(&store).unwrap();

        // Sorted first (newest): an incomplete package — `alc.dll` present but
        // `code_analysis.dll` missing, so `search_dir_recursive` returns Err.
        let broken = store.join(format!(
            "{DOTNET_TOOL_PACKAGE_PREFIX}.99.0/tools/net8.0/any"
        ));
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(ALC_DLL), b"").unwrap();

        // Sorted second (older): a complete toolchain.
        let good = store.join(format!(
            "{DOTNET_TOOL_PACKAGE_PREFIX}.17.0/tools/net8.0/any"
        ));
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join(ALC_DLL), b"").unwrap();
        std::fs::write(good.join(CODE_ANALYSIS_DLL), b"").unwrap();

        // Sanity: the broken package really does make the per-dir scan fail.
        assert!(
            search_dir_recursive(&store.join(format!("{DOTNET_TOOL_PACKAGE_PREFIX}.99.0")))
                .is_err(),
            "test setup: the incomplete package dir must produce an error"
        );

        let tc = search_dotnet_tool_store(&store)
            .expect("an incomplete package dir must not abort the tool-store scan")
            .expect("the complete toolchain in the later package dir must be found");
        assert_eq!(tc.alc, good.join(ALC_DLL));
    }

    /// Multiple tool-store package directories matching the AL prefix must be
    /// ordered numerically: `…tools.17.x` beats `…tools.9.x` even though `9`
    /// sorts after `17` as a string.
    #[test]
    fn search_dotnet_tool_store_prefers_numerically_newest_package_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".store");
        std::fs::create_dir_all(&store).unwrap();
        let mut leaves = Vec::new();
        for suffix in ["9.x", "17.x"] {
            let leaf = store.join(format!(
                "{DOTNET_TOOL_PACKAGE_PREFIX}.{suffix}/tools/net8.0/any"
            ));
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(leaf.join(ALC_DLL), b"").unwrap();
            std::fs::write(leaf.join(CODE_ANALYSIS_DLL), b"").unwrap();
            leaves.push(leaf);
        }

        let tc = search_dotnet_tool_store(&store)
            .expect("tool-store search failed")
            .expect("expected AL package");
        assert_eq!(
            tc.alc,
            leaves[1].join(ALC_DLL),
            "the 17.x package must beat the 9.x package"
        );
    }

    /// One store package dir holding several versions must deterministically
    /// select the numerically newest, not the first `read_dir` hit.
    #[test]
    fn search_dir_recursive_selects_newest_version_deterministically() {
        let tmp = tempfile::tempdir().unwrap();
        let mut leaves = Vec::new();
        for version in ["9.1.0.0", "17.0.34.45391", "16.9.99.0"] {
            let leaf = tmp.path().join(format!("pkg/{version}/tools/net8.0/any"));
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(leaf.join(ALC_DLL), b"").unwrap();
            std::fs::write(leaf.join(CODE_ANALYSIS_DLL), b"").unwrap();
            leaves.push(leaf);
        }

        let tc = search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .expect("expected a toolchain");
        assert_eq!(
            tc.alc,
            leaves[1].join(ALC_DLL),
            "17.x must win over 9.x/16.x"
        );
        assert_eq!(tc.version, "17.0.34.45391");
    }

    /// The AL 18 tool ships `tools/net8.0/any` and `tools/net10.0/any`. Path
    /// order put `net10.0` first, whose CodeAnalysis needs .NET 10, while the
    /// semantic bridge runs on .NET 8 and could not load it.
    #[test]
    fn search_dir_recursive_prefers_the_bridge_framework_within_a_version() {
        let tmp = tempfile::tempdir().unwrap();
        for framework in ["net10.0", "net8.0"] {
            write_minimal_toolchain(
                &tmp.path()
                    .join(format!("pkg/18.0.43.1464/tools/{framework}/any")),
            );
        }

        let tc = search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .expect("expected a toolchain");
        assert_eq!(
            tc.alc,
            tmp.path()
                .join("pkg/18.0.43.1464/tools/net8.0/any")
                .join(ALC_DLL)
        );
    }

    /// A dotnet tool store routinely holds a dangling symlink after a version
    /// is removed, and a store may hold a directory the user cannot read.
    /// Neither may hide the toolchain that is there.
    #[test]
    fn search_dir_recursive_walks_past_a_dangling_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let leaf = tmp.path().join("pkg/17.0.0.0/tools/net8.0/any");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join(ALC_DLL), b"").unwrap();
        std::fs::write(leaf.join(CODE_ANALYSIS_DLL), b"").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            tmp.path().join("pkg/removed-version"),
            tmp.path().join("pkg/dangling"),
        )
        .unwrap();

        let tc = search_dir_recursive(tmp.path())
            .expect("a dangling symlink must not abort the search")
            .expect("the installed toolchain must still be found");
        assert_eq!(tc.alc, leaf.join(ALC_DLL));
    }

    /// A root that cannot be read is still an error: there is nothing to
    /// search and the caller asked for that exact directory.
    #[test]
    fn search_dir_recursive_reports_an_unreadable_root() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("not-there");
        assert!(search_dir_recursive(&missing).is_err());
    }

    /// An incomplete newer candidate (alc.dll without CodeAnalysis) must not
    /// mask a complete older install.
    #[test]
    fn search_dir_recursive_skips_incomplete_candidate_for_complete_one() {
        let tmp = tempfile::tempdir().unwrap();
        let broken = tmp.path().join("pkg/17.0.0.0/tools/net8.0/any");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(ALC_DLL), b"").unwrap();
        let complete = tmp.path().join("pkg/16.0.0.0/tools/net8.0/any");
        std::fs::create_dir_all(&complete).unwrap();
        std::fs::write(complete.join(ALC_DLL), b"").unwrap();
        std::fs::write(complete.join(CODE_ANALYSIS_DLL), b"").unwrap();

        let tc = search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .expect("complete candidate must be found");
        assert_eq!(tc.alc, complete.join(ALC_DLL));
    }

    #[test]
    fn search_dir_recursive_finds_alc_in_nested_layout() {
        // Mirrors `<.store-root>/<pkg>/<ver>/.../tools/net8.0/any/alc.dll` layout.
        let tmp = tempfile::tempdir().unwrap();
        let leaf = tmp.path().join("a/b/c/d/tools/net8.0/any");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join(ALC_DLL), b"").unwrap();
        std::fs::write(leaf.join(CODE_ANALYSIS_DLL), b"").unwrap();

        let tc = search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .expect("expected to find alc.dll deep");
        assert_eq!(tc.alc, leaf.join(ALC_DLL));
    }

    #[test]
    fn search_dir_recursive_no_alc_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let leaf = tmp.path().join("a/b/c");
        std::fs::create_dir_all(&leaf).unwrap();
        // Put a sibling DLL but not alc.dll.
        std::fs::write(leaf.join("Other.dll"), b"").unwrap();

        assert!(search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .is_none());
    }

    #[test]
    fn search_dir_recursive_has_no_arbitrary_depth_cutoff() {
        let tmp = tempfile::tempdir().unwrap();
        let mut leaf = tmp.path().to_path_buf();
        for level in 0..24 {
            leaf.push(format!("level-{level}"));
        }
        write_minimal_toolchain(&leaf);

        let toolchain = search_dir_recursive(tmp.path())
            .expect("recursive search failed")
            .expect("deep toolchain must be discoverable");
        assert_eq!(toolchain.alc, leaf.join(ALC_DLL));
    }

    /// Serializes tests that mutate process-global env (`PATH`, `AL_TOOL_PATH`,
    /// `AL_DOTNET_PATH`).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// RAII guard that serialises on `ENV_LOCK`, pins `AL_DOTNET_PATH` to a
    /// chosen value (or unsets it) for the guard's lifetime, then restores the
    /// previous value on drop. Keeps `dotnet_program()` resolution deterministic
    /// across tests regardless of the developer's ambient environment.
    struct DotnetEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: Option<OsString>,
    }

    impl DotnetEnvGuard {
        fn set(value: Option<&std::ffi::OsStr>) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::env::var_os(DOTNET_PATH_ENV);
            // SAFETY: synchronised via ENV_LOCK held in `_lock`.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(DOTNET_PATH_ENV, v),
                    None => std::env::remove_var(DOTNET_PATH_ENV),
                }
            }
            Self { _lock: lock, prev }
        }
    }

    impl Drop for DotnetEnvGuard {
        fn drop(&mut self) {
            // SAFETY: synchronised via ENV_LOCK still held in `_lock`.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(DOTNET_PATH_ENV, v),
                    None => std::env::remove_var(DOTNET_PATH_ENV),
                }
            }
        }
    }

    /// Create an executable file under `dir` named `name` and return its path.
    /// On Unix the execute bit is set; elsewhere a plain file suffices because
    /// `is_executable_file` only checks existence there.
    fn write_executable(dir: &std::path::Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    #[test]
    fn dotnet_program_defaults_to_dotnet_when_unset() {
        let _g = DotnetEnvGuard::set(None);
        assert_eq!(dotnet_program(), OsString::from("dotnet"));
    }

    #[test]
    fn dotnet_program_uses_custom_executable_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = write_executable(tmp.path(), "my-dotnet");
        let _g = DotnetEnvGuard::set(Some(exe.as_os_str()));
        assert_eq!(dotnet_program(), exe.clone().into_os_string());
    }

    #[test]
    fn dotnet_program_preserves_invalid_override_for_spawn_error() {
        let missing = std::ffi::OsStr::new("/no/such/dotnet-xyz-does-not-exist");
        let _g = DotnetEnvGuard::set(Some(missing));
        assert_eq!(dotnet_program(), missing);
    }

    #[test]
    fn dotnet_command_uses_the_given_program() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = write_executable(tmp.path(), "custom-dotnet");
        // AL_DOTNET_PATH names another host. dotnet_command must not read it.
        let _g = DotnetEnvGuard::set(Some(std::ffi::OsStr::new("/env/override/dotnet")));
        let cmd = dotnet_command(exe.as_os_str(), std::path::Path::new("/x/alc.dll"));
        assert_eq!(cmd.get_program(), exe.as_os_str());
        // The program must not disturb the roll-forward env or the alc arg.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.first().map(String::as_str), Some("/x/alc.dll"));
        let rf = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("DOTNET_ROLL_FORWARD"))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(rf.as_deref(), Some("Major"));
    }

    fn write_minimal_toolchain(dir: &std::path::Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(ALC_DLL), b"").unwrap();
        std::fs::write(dir.join(CODE_ANALYSIS_DLL), b"").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn search_dir_recursive_rejects_symlink_escaping_root() {
        // A symlink planted inside the search root pointing outside it must NOT
        // let discovery pick up an alc.dll that lives outside the root.
        let outside = tempfile::tempdir().unwrap();
        write_minimal_toolchain(&outside.path().join("evil"));

        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("evil"), root.path().join("link")).unwrap();

        // Without the bounds check, the traversal would follow `link` into
        // `outside/evil` and return its alc.dll. With the fix it must not.
        assert!(
            search_dir_recursive(root.path())
                .expect("recursive search failed")
                .is_none(),
            "search escaped the root via a symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn search_dir_recursive_still_finds_real_subdir_alongside_symlink() {
        // The bounds check must not break legitimate in-root discovery.
        let outside = tempfile::tempdir().unwrap();
        write_minimal_toolchain(&outside.path().join("evil"));

        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("evil"), root.path().join("link")).unwrap();
        let real = root.path().join("real/tools/net8.0/any");
        write_minimal_toolchain(&real);

        let tc = search_dir_recursive(root.path())
            .expect("recursive search failed")
            .expect("in-root toolchain should be found");
        // Resolve symlinks on the temp dir prefix (macOS /var -> /private/var).
        let expected = std::fs::canonicalize(real.join(ALC_DLL)).unwrap();
        let got = std::fs::canonicalize(&tc.alc).unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn search_path_for_missing_command_returns_none() {
        // A command that cannot exist on PATH must be handled gracefully.
        let path = std::env::var_os("PATH");
        assert!(search_path_for(
            "al-lsp-definitely-not-a-real-command-xyz",
            path.as_deref(),
            None
        )
        .expect("PATH discovery failed")
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn search_path_for_discovers_toolchain_via_which() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Lay out a fake `alc` executable next to a real alc.dll payload.
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        write_minimal_toolchain(bin);
        // The discovery shells out to `which alc`, which needs an executable
        // named `alc` on PATH; create one and mark it executable.
        let alc_exe = bin.join("alc");
        std::fs::write(&alc_exe, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&alc_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let orig_path = std::env::var_os("PATH");
        let new_path = match &orig_path {
            Some(p) => {
                let mut joined = std::ffi::OsString::from(bin);
                joined.push(":");
                joined.push(p);
                joined
            }
            None => std::ffi::OsString::from(bin),
        };
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe { std::env::set_var("PATH", &new_path) };

        let result = search_path_for("alc", Some(new_path.as_os_str()), None);

        // Restore PATH before asserting so a failure can't leak state.
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            match orig_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }

        let tc = result
            .expect("PATH discovery command failed")
            .expect("toolchain not discovered via `which alc`");
        assert_eq!(tc.alc, bin.join(ALC_DLL));
        assert!(tc.code_analysis.is_file());
    }

    /// A program file named `name` in `dir`, as `which` or `where` finds it.
    fn write_command(dir: &Path, name: &str) {
        #[cfg(windows)]
        std::fs::write(dir.join(format!("{name}.exe")), b"").unwrap();
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn toolchain_on_path(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        write_minimal_toolchain(dir);
        write_command(dir, "alc");
    }

    /// `where alc` looked in the working directory first, and nothing checked
    /// that the folder it found lay outside the project, so a repository that
    /// ships `alc` and a CodeAnalysis DLL had the bridge load that DLL.
    #[test]
    fn a_path_toolchain_inside_the_project_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let inside = project.join("tools");
        let outside = tmp.path().join("sdk");
        toolchain_on_path(&inside);
        toolchain_on_path(&outside);
        let path = std::env::join_paths([&inside, &outside]).unwrap();

        let found = search_path_for("alc", Some(&path), Some(&project))
            .unwrap()
            .expect("the toolchain outside the project");
        assert_eq!(found.alc, outside.join(ALC_DLL));

        let only_inside = std::env::join_paths([&inside]).unwrap();
        assert!(search_path_for("alc", Some(&only_inside), Some(&project))
            .unwrap()
            .is_none());
        let unguarded = search_path_for("alc", Some(&only_inside), None)
            .unwrap()
            .expect("without a guard the folder is a toolchain");
        assert_eq!(unguarded.alc, inside.join(ALC_DLL));
    }

    /// A folder outside the project whose DLL is a link into it.
    #[cfg(unix)]
    #[test]
    fn a_path_toolchain_linked_into_the_project_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let inside = project.join("tools");
        toolchain_on_path(&inside);
        let outside = tmp.path().join("sdk");
        std::fs::create_dir_all(&outside).unwrap();
        for entry in std::fs::read_dir(&inside).unwrap() {
            let entry = entry.unwrap();
            std::os::unix::fs::symlink(entry.path(), outside.join(entry.file_name())).unwrap();
        }
        let path = std::env::join_paths([&outside]).unwrap();
        assert!(search_path_for("alc", Some(&path), Some(&project))
            .unwrap()
            .is_none());
    }

    /// An empty or relative entry names a folder under the working directory.
    #[cfg(unix)]
    #[test]
    fn relative_path_entries_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        toolchain_on_path(&dir);
        let working_dir = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for _ in working_dir.components().skip(1) {
            relative.push("..");
        }
        relative.push(dir.strip_prefix("/").unwrap());
        assert!(working_dir.join(&relative).join(ALC_DLL).is_file());
        let path = std::env::join_paths([PathBuf::new(), relative]).unwrap();
        assert!(search_path_for("alc", Some(&path), None).unwrap().is_none());
    }

    /// The inside check on this platform's path form.
    #[test]
    fn the_inside_check_reads_the_platform_path_form() {
        #[cfg(windows)]
        let (root, inside, outside) = (r"C:\repo", r"C:\repo\tools\alc.dll", r"C:\sdk\alc.dll");
        #[cfg(not(windows))]
        let (root, inside, outside) = ("/repo", "/repo/tools/alc.dll", "/sdk/alc.dll");
        assert!(crate::trust::names_a_project_file(
            Path::new(inside),
            Path::new(root)
        ));
        assert!(!crate::trust::names_a_project_file(
            Path::new(outside),
            Path::new(root)
        ));
        assert!(crate::trust::names_a_project_file(
            &Path::new(root).join("tools").join("..").join("tools"),
            Path::new(root)
        ));
    }

    #[test]
    fn find_toolchain_uses_al_tool_path_direct_layout() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("toolchain");
        write_minimal_toolchain(&dir);

        let orig = std::env::var_os("AL_TOOL_PATH");
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe { std::env::set_var("AL_TOOL_PATH", &dir) };

        let result = find_toolchain();

        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            match orig {
                Some(v) => std::env::set_var("AL_TOOL_PATH", v),
                None => std::env::remove_var("AL_TOOL_PATH"),
            }
        }

        let tc = result.expect("AL_TOOL_PATH toolchain should be discovered");
        assert_eq!(tc.alc, dir.join(ALC_DLL));
    }

    #[test]
    fn find_toolchain_uses_al_tool_path_nested_layout() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().unwrap();
        // alc.dll buried below AL_TOOL_PATH — exercises the recursive fallback.
        let leaf = tmp.path().join("root/tools/net8.0/any");
        write_minimal_toolchain(&leaf);

        let orig = std::env::var_os("AL_TOOL_PATH");
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe { std::env::set_var("AL_TOOL_PATH", tmp.path().join("root")) };

        let result = find_toolchain();

        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            match orig {
                Some(v) => std::env::set_var("AL_TOOL_PATH", v),
                None => std::env::remove_var("AL_TOOL_PATH"),
            }
        }

        let tc = result.expect("nested AL_TOOL_PATH toolchain should be discovered");
        assert_eq!(tc.alc, leaf.join(ALC_DLL));
    }

    #[test]
    fn invalid_explicit_al_tool_path_is_not_reported_as_missing_toolchain() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let invalid = tmp.path().join("missing");
        let original = std::env::var_os("AL_TOOL_PATH");
        // SAFETY: synchronised via ENV_LOCK above.
        unsafe { std::env::set_var("AL_TOOL_PATH", &invalid) };

        let result = find_toolchain();

        // SAFETY: synchronised via ENV_LOCK above.
        unsafe {
            match original {
                Some(value) => std::env::set_var("AL_TOOL_PATH", value),
                None => std::env::remove_var("AL_TOOL_PATH"),
            }
        }
        assert!(matches!(
            result,
            Err(DiscoveryError::ToolchainDirectory { path, .. }) if path == invalid
        ));
    }
}
