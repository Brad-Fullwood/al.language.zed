//! Workspace health checks used by `al doctor` and `al setup`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use al_project::toolchain::{validate_toolchain, ToolchainValidation};

use crate::Workspace;

mod dependencies;
#[cfg(test)]
mod dependency_tests;
mod launch_targets;

/// The longest `dotnet --version` may run before the diagnostic kills it.
const DOTNET_VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the diagnostic checks whether `dotnet --version` has exited.
const DOTNET_VERSION_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub altool_installed: bool,
    pub toolchain: Option<ToolchainInfo>,
    pub toolchain_validation: Option<ToolchainValidation>,
    pub project: Option<ProjectInfo>,
    /// Informational comparisons only. Never include raw launch values or parser errors.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub launch_targets: Vec<String>,
    pub dotnet_version: Option<String>,
    pub indexed_symbols: usize,
    pub workspace_files: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolchainInfo {
    pub version: String,
    pub alc: String,
    pub code_analysis: String,
    pub dotnet_root: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub root: String,
    pub packages: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_issues: Vec<dependencies::DependencyIssue>,
}

/// Run a full health check on the workspace.
///
/// Uses `try_read()` on async locks, returns `None` for fields that are
/// currently locked (e.g., during initialization).
pub fn doctor(workspace: &Workspace) -> DoctorReport {
    // The guards are dropped before `dotnet` runs. The version check can take
    // up to `DOTNET_VERSION_TIMEOUT`, and holding a read guard through it would
    // block writers of the toolchain and project for that long.
    let (altool_installed, toolchain_info, toolchain_validation, mut loaded, dotnet_root) = {
        let tc = workspace.toolchain.try_read().ok();
        let project = workspace.project.try_read().ok();

        let tc_ref = tc.as_ref().and_then(|guard| guard.as_ref());

        let toolchain_info = tc_ref.map(|t| ToolchainInfo {
            version: t.version.clone(),
            alc: t.alc.display().to_string(),
            code_analysis: t.code_analysis.display().to_string(),
            dotnet_root: t.dotnet_root.display().to_string(),
        });

        let toolchain_validation = tc_ref.map(validate_toolchain);

        let loaded = project.as_deref().and_then(Option::as_ref);
        let dotnet_root = tc_ref.map(|t| t.dotnet_root.clone());

        (
            tc_ref.is_some(),
            toolchain_info,
            toolchain_validation,
            loaded.cloned(),
            dotnet_root,
        )
    };

    let project_info = loaded.as_mut().map(|p| {
        if let Some(paths) = workspace
            .package_diagnostics
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .paths
            .as_ref()
        {
            p.packages.clone_from(paths);
        }
        ProjectInfo {
            name: p.app_json.name.clone(),
            publisher: p.app_json.publisher.clone(),
            version: p.app_json.version.clone(),
            root: p.root.display().to_string(),
            packages: p.packages.len(),
            dependency_issues: dependencies::issues(workspace, p),
        }
    });

    // Read both files afresh after releasing the workspace locks. The project
    // caches only the configuration selected for commands.
    let launch_targets = loaded
        .as_ref()
        .map(|p| launch_targets::compare(&p.root))
        .unwrap_or_default();

    // Use the toolchain's own `dotnet` when it has one, so the version shown is
    // the one the toolchain runs on. Otherwise use whatever `dotnet` PATH finds.
    let dotnet = dotnet_root
        .map(|root| root.join(format!("dotnet{}", std::env::consts::EXE_SUFFIX)))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("dotnet"));
    let dotnet_version = dotnet_version_of(&dotnet);

    DoctorReport {
        altool_installed,
        toolchain: toolchain_info,
        toolchain_validation,
        project: project_info,
        launch_targets,
        dotnet_version,
        indexed_symbols: workspace.symbols.len(),
        workspace_files: workspace.file_index.len(),
    }
}

/// Runs `dotnet --version` and returns its trimmed output. A process that has
/// not exited by `DOTNET_VERSION_TIMEOUT` is killed. The result is `None` after
/// a timeout, a failed spawn, a non-zero exit, or empty output.
fn dotnet_version_of(dotnet: &Path) -> Option<String> {
    let mut child = Command::new(dotnet)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + DOTNET_VERSION_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(DOTNET_VERSION_POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut stdout = Vec::new();
    child.stdout.take()?.read_to_end(&mut stdout).ok()?;
    let version = String::from_utf8_lossy(&stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_empty_workspace() {
        let ws = Workspace::new();
        let report = doctor(&ws);

        assert!(!report.altool_installed);
        assert!(report.toolchain.is_none());
        assert!(report.toolchain_validation.is_none());
        assert!(report.project.is_none());
        assert_eq!(report.indexed_symbols, 0);
        assert_eq!(report.workspace_files, 0);
    }

    #[test]
    fn doctor_report_serializes_to_json() {
        let ws = Workspace::new();
        let report = doctor(&ws);

        let json = serde_json::to_value(&report).unwrap();
        assert!(json["altoolInstalled"].is_boolean());
        assert!(json["indexedSymbols"].is_number());
        assert!(json["workspaceFiles"].is_number());
        assert!(json.get("launchTargets").is_none());
    }

    #[test]
    fn doctor_compares_scaffolded_targets_without_selecting_or_exposing_them() {
        use al_project::scaffold::{create_project, ScaffoldConfig};
        let dir = tempfile::Builder::new()
            .prefix("AL project ")
            .tempdir()
            .unwrap();
        let config = ScaffoldConfig {
            tenant: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            environment: Some("Private Sandbox".into()),
            ..Default::default()
        };
        create_project(dir.path(), &config).unwrap();
        let ws = Workspace::new();
        *ws.project.try_write().unwrap() =
            Some(al_project::project::find_project(dir.path()).unwrap());
        let report = || serde_json::to_value(doctor(&ws)).unwrap();
        assert!(report().get("launchTargets").is_none());

        let path = dir.path().join(".vscode/launch.json");
        let mut launch: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        launch["configurations"][0]["environmentName"] = "Other Sandbox".into();
        let changed = serde_json::to_vec(&launch).unwrap();
        std::fs::write(&path, &changed).unwrap();
        let json = report();
        assert_eq!(
            json["launchTargets"],
            serde_json::json!([
                ".zed/debug.json and .vscode/launch.json differ for cloud launch: environmentName."
            ])
        );
        assert_eq!(std::fs::read(path).unwrap(), changed);
        let project = ws.project.try_read().unwrap();
        assert_eq!(project.as_ref().unwrap().server_configs.len(), 4);
    }

    /// Held by each test that writes and runs a script. A fork in one test while
    /// another still has its new script open for writing makes the exec fail
    /// with `ETXTBSY`.
    #[cfg(unix)]
    static SCRIPT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Writes an executable script named `dotnet` into `dir`.
    #[cfg(unix)]
    fn write_dotnet_script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("dotnet");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn dotnet_version_of_times_out_on_a_hung_process() {
        let _lock = SCRIPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let dotnet = write_dotnet_script(dir.path(), "#!/bin/sh\nexec sleep 300\n");
        let started = Instant::now();
        let version = dotnet_version_of(&dotnet);
        let elapsed = started.elapsed();
        assert_eq!(version, None);
        assert!(
            elapsed < Duration::from_secs(30),
            "dotnet --version ran for {elapsed:?}, so the {DOTNET_VERSION_TIMEOUT:?} timeout did not stop it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dotnet_version_of_reads_the_version_output() {
        let _lock = SCRIPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let dotnet = write_dotnet_script(dir.path(), "#!/bin/sh\necho 8.0.100\n");
        // A fork in another test of this binary can still hold the script open
        // for a moment, so a failed exec is tried again.
        let version = (0..20).find_map(|_| {
            dotnet_version_of(&dotnet).or_else(|| {
                std::thread::sleep(Duration::from_millis(100));
                None
            })
        });
        assert_eq!(version.as_deref(), Some("8.0.100"));
    }
}
