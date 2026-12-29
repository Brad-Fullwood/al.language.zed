//! The first diagnostic of a new install, from the server Zed already runs.
//!
//! Standard route checked: the `AL: Doctor` task. It runs `al-explorer` by
//! name, and a Zed task cannot address the copy the extension downloaded, so
//! it fails with "command not found" exactly when a new user needs it. The
//! report here needs no `al-explorer`. Only the explicit task checks its version.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use al_workspace::DoctorReport;

const RELEASES: &str = "https://github.com/Brad-Fullwood/al.language.zed/releases";

/// The title of the code action and of the button on the notice.
pub(crate) const DOCTOR: &str = "AL: Doctor";

/// Startup and Doctor inspect the server's PATH without running a shell.
/// The explicit probe inherits PATH from the actual Zed task instead.
pub(crate) fn find_explorer() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    search(&path, &executable_names())
}

/// The file names `al-explorer` can have. Windows takes the extensions of
/// `PATHEXT`, as its shells do.
fn executable_names() -> Vec<String> {
    if cfg!(windows) {
        let extensions = std::env::var("PATHEXT").unwrap_or_default();
        windows_names(&extensions)
    } else {
        vec!["al-explorer".to_string()]
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_names(extensions: &str) -> Vec<String> {
    let extensions = if extensions.trim().is_empty() {
        ".COM;.EXE;.BAT;.CMD"
    } else {
        extensions
    };
    extensions
        .split(';')
        .map(str::trim)
        .filter(|extension| extension.starts_with('.') && !extension.contains(['/', '\\']))
        .map(|extension| format!("al-explorer{}", extension.to_ascii_lowercase()))
        .collect()
}

/// The first of `names` in a folder of `path` that can be run. A relative
/// entry names a folder of the project and is skipped.
fn search(path: &OsStr, names: &[String]) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_file() {
        return false;
    }
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // Mode bits alone cannot tell whether this user can execute the file.
    // SAFETY: name is a live, nul-terminated path for the duration of the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Called only by the standalone `al-lsp --check-task-cli` invocation.
/// A server-side login shell cannot reproduce a task's shell settings.
pub async fn check_task_cli() -> String {
    let expected = al_protocol::identity::DAEMON_VERSION;
    let header = format!("Expected release: {expected}");
    let Some(path) = find_explorer() else {
        return format!(
            "{header}\nal-explorer not found on the task PATH (absolute entries only)."
        );
    };
    let display = al_project::trust::escape_controls(&path.to_string_lossy());
    let header = format!("{header}\nTask CLI: {display}");
    // Windows can resolve batch files through PATHEXT. Do not invoke cmd.exe.
    if cfg!(windows)
        && !matches!(
            path.extension().and_then(OsStr::to_str),
            Some("exe" | "com")
        )
    {
        return format!("{header}\nCLI present, version unavailable for a shell script.");
    }
    let version = match cli_version(&path).await {
        Err(_) => return format!("{header}\nCLI present, --version timed out after 3 seconds."),
        Ok(None) => {
            return format!(
                "{header}\nCLI present, version unavailable. Older releases may reject --version."
            )
        }
        Ok(Some(version)) => version,
    };
    let comparison = if version == expected {
        "matches the server release"
    } else if al_symbols::model::version_at_least(&version, expected) {
        "newer than the server release"
    } else {
        "older than the server release"
    };
    format!(
        "{header}\nal-explorer {version} {comparison}.\n\
         This comparison is advisory. It cannot establish build identity or protocol compatibility."
    )
}

async fn cli_version(path: &Path) -> Result<Option<String>, tokio::time::error::Elapsed> {
    let mut command = tokio::process::Command::new(path);
    // kill_on_drop covers only the direct child. A wrapper can start helpers
    // that inherit its output pipe and keep the probe waiting for EOF.
    #[cfg(unix)]
    command.process_group(0);
    let Ok(mut child) = command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return Ok(None);
    };
    let timeout = std::time::Duration::from_secs(3);
    let result = tokio::time::timeout(timeout, read_cli_version(&mut child)).await;
    // On timeout or an aborted read, signal the private group before reaping
    // its leader. After a completed wait Tokio clears the id, which may be reused.
    #[cfg(unix)]
    if let Some(group) = child.id().filter(|&id| id > 1) {
        // SAFETY: process_group(0) made this child the leader of its own group.
        unsafe { libc::killpg(group as libc::pid_t, libc::SIGKILL) };
    }
    result
}

/// Clap prints one product name and a numeric release. Cap the read before
/// waiting and never echo arbitrary stdout or error text from PATH.
async fn read_cli_version(child: &mut tokio::process::Child) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut output = String::new();
    child
        .stdout
        .take()?
        .take(257)
        .read_to_string(&mut output)
        .await
        .ok()?;
    if output.len() > 256 || !child.wait().await.ok()?.success() {
        return None;
    }
    let version = output.trim().strip_prefix("al-explorer ")?;
    let mut parts = version.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.parse::<u64>().ok()?.to_string() != part {
            return None;
        }
    }
    parts.next().is_none().then(|| version.to_owned())
}

/// How to put `al-explorer` on `PATH` on this machine.
fn install_instruction() -> String {
    let shell = std::env::var("SHELL").unwrap_or_default();
    instruction_for(std::env::consts::OS, std::env::consts::ARCH, &shell)
}

/// The archive is kept together, because `al-explorer` starts the `al-lsp`
/// beside it.
fn instruction_for(os: &str, arch: &str, shell: &str) -> String {
    let version = al_protocol::identity::DAEMON_VERSION;
    let add = |folder: &str| {
        if shell.ends_with("fish") {
            format!("run `fish_add_path {folder}`")
        } else {
            let file = if shell.ends_with("zsh") {
                "~/.zprofile"
            } else {
                "~/.profile"
            };
            format!("add `export PATH=\"{folder}:$PATH\"` to {file}")
        }
    };
    // The archives have no top folder, so each gets one named after it.
    let (archive, folder, add) = if os == "windows" {
        let name = format!("al-windows-{arch}");
        let folder = format!("%LOCALAPPDATA%\\Programs\\{name}");
        let add = format!("add {folder} to the `Path` variable of your user account");
        (format!("{name}.zip"), folder, add)
    } else {
        let name = format!("al-{os}-{arch}");
        let folder = format!("$HOME/.local/opt/{name}");
        let add = add(&folder);
        (format!("{name}.tar.gz"), folder, add)
    };
    format!(
        "Extract {archive} of version {version} from {RELEASES} into a new folder {folder}, \
         {add}, and restart Zed."
    )
}

/// The one notice about a missing `al-explorer`.
pub(crate) fn missing_explorer_notice() -> String {
    format!(
        "The server PATH has no al-explorer. The task shell may add it. \
         Open \"{DOCTOR}\" for the optional task check. Install only if needed. {}",
        install_instruction()
    )
}

/// What `AL: Doctor` shows.
pub(crate) fn doctor_text(report: &DoctorReport, server: &Path, explorer: Option<&Path>) -> String {
    let mut lines = vec![DOCTOR.to_string(), String::new()];
    let mut line = |ok: bool, text: String| {
        lines.push(format!("{} {text}", if ok { "[OK]" } else { "[!!]" }));
    };
    line(
        true,
        format!(
            "Language server {}, {}",
            al_protocol::identity::DAEMON_VERSION,
            al_project::trust::escape_controls(&server.to_string_lossy())
        ),
    );
    match &report.project {
        Some(project) => line(
            true,
            format!(
                "Project {} by {}, version {}, {} symbol packages, {}",
                project.name, project.publisher, project.version, project.packages, project.root
            ),
        ),
        None => line(false, "Project: no app.json was loaded.".to_string()),
    }
    if let Some(project) = &report.project {
        for issue in &project.dependency_issues {
            line(
                false,
                al_project::trust::escape_controls(&issue.to_string()),
            );
        }
    }
    match &report.toolchain {
        Some(toolchain) => line(
            true,
            format!("ALTool {}, {}", toolchain.version, toolchain.alc),
        ),
        None => line(
            false,
            format!(
                "ALTool is not installed. Run `{}`.",
                al_project::toolchain::INSTALL_CMD
            ),
        ),
    }
    match &report.dotnet_version {
        Some(version) => line(true, format!(".NET SDK {version}")),
        None => line(
            false,
            ".NET SDK was not found. ALTool needs it: https://dotnet.microsoft.com/download"
                .to_string(),
        ),
    }
    line(
        report.indexed_symbols > 0 && report.workspace_files > 0,
        format!(
            "{} symbols indexed, {} project files",
            report.indexed_symbols, report.workspace_files
        ),
    );
    match explorer {
        Some(path) => line(
            true,
            format!(
                "al-explorer on the server PATH, {}",
                al_project::trust::escape_controls(&path.to_string_lossy())
            ),
        ),
        None => line(
            false,
            format!(
                "al-explorer is not on PATH for the server. Install only if needed. {}",
                install_instruction()
            ),
        ),
    }
    lines.push(
        "[info] The task shell may have a different PATH. To check it, run the language server \
         path above with --check-task-cli as a Zed task. This runs al-explorer --version. \
         Only do this on a trusted PATH."
            .into(),
    );
    for note in &report.launch_targets {
        lines.push(format!("[info] {note}"));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Whether this process is the one that shows the notice. The marker is
/// created once per user, so two servers that start together show it once.
pub(crate) fn claim_notice(marker: &Path) -> bool {
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> DoctorReport {
        DoctorReport {
            altool_installed: false,
            toolchain: None,
            toolchain_validation: None,
            project: None,
            launch_targets: Vec::new(),
            dotnet_version: Some("8.0.100".to_string()),
            indexed_symbols: 0,
            workspace_files: 0,
        }
    }

    fn program(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "").expect("write a program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make it executable");
        }
        path
    }

    /// Runs on Windows too, where the names come from `PATHEXT`.
    #[test]
    fn the_search_finds_the_program_on_an_absolute_path_entry() {
        let root = tempfile::tempdir().expect("temporary directory");
        let empty = root.path().join("empty");
        let bin = root.path().join("with space");
        for dir in [&empty, &bin] {
            std::fs::create_dir(dir).expect("create a folder");
        }
        let names = executable_names();
        let path = std::env::join_paths([Path::new("relative"), &empty, &bin]).expect("a PATH");
        assert_eq!(search(&path, &names), None);
        let name = if cfg!(windows) {
            "al-explorer.exe"
        } else {
            "al-explorer"
        };
        let installed = program(&bin, name);
        assert_eq!(search(&path, &names), Some(installed));
    }

    #[test]
    fn windows_names_follow_pathext() {
        assert_eq!(
            windows_names(".EXE; .CMD;"),
            ["al-explorer.exe", "al-explorer.cmd"]
        );
        assert!(windows_names("").contains(&"al-explorer.exe".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_the_execute_bit_is_not_a_program() {
        let root = tempfile::tempdir().expect("temporary directory");
        std::fs::write(root.path().join("al-explorer"), "").expect("write a file");
        assert_eq!(
            search(root.path().as_os_str(), &["al-explorer".to_string()]),
            None
        );
    }

    #[test]
    fn the_instruction_fits_the_platform_and_shell() {
        let fish = instruction_for("linux", "x86_64", "/usr/bin/fish");
        assert!(fish.contains("al-linux-x86_64.tar.gz"), "{fish}");
        assert!(
            fish.contains("fish_add_path $HOME/.local/opt/al-linux-x86_64"),
            "{fish}"
        );
        assert!(
            fish.contains("into a new folder $HOME/.local/opt/al-linux-x86_64,"),
            "{fish}"
        );
        let mac = instruction_for("macos", "aarch64", "/bin/zsh");
        assert!(mac.contains("al-macos-aarch64.tar.gz"), "{mac}");
        assert!(mac.contains("~/.zprofile"), "{mac}");
        let windows = instruction_for("windows", "x86_64", "");
        assert!(windows.contains("al-windows-x86_64.zip"), "{windows}");
        assert!(
            windows.contains("`Path`") && !windows.contains("export"),
            "{windows}"
        );
    }

    #[test]
    fn launch_differences_are_informational() {
        let mut report = report();
        report
            .launch_targets
            .push("Different environmentName.".into());
        let text = doctor_text(&report, Path::new("al-lsp"), None);
        assert!(text.contains("[info] Different environmentName."));
    }

    #[test]
    fn the_report_names_what_is_missing_and_what_is_there() {
        let server = Path::new("managed/al-lsp");
        let missing = doctor_text(&report(), server, None);
        assert!(
            missing.contains("[!!] al-explorer is not on PATH"),
            "{missing}"
        );
        assert!(missing.contains(RELEASES), "{missing}");
        assert!(
            missing.contains("[!!] ALTool is not installed"),
            "{missing}"
        );
        assert!(missing.contains("[OK] .NET SDK 8.0.100"), "{missing}");
        assert!(missing.contains("managed/al-lsp"), "{missing}");

        let found = doctor_text(&report(), server, Some(Path::new("bin/al-explorer")));
        assert!(found.contains("[OK] al-explorer"), "{found}");
        assert!(!found.contains(RELEASES), "{found}");
    }

    #[test]
    fn the_notice_is_claimed_once() {
        let root = tempfile::tempdir().expect("temporary directory");
        let marker = root.path().join("al-lsp").join(".notice");
        assert!(claim_notice(&marker));
        assert!(!claim_notice(&marker));
    }
}
