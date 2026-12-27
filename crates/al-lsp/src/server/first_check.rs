//! The first diagnostic of a new install, from the server Zed already runs.
//!
//! Standard route checked: the `AL: Doctor` task. It runs `al-explorer` by
//! name, and a Zed task cannot address the copy the extension downloaded, so
//! it fails with "command not found" exactly when a new user needs it. The
//! report here needs no `al-explorer` and says whether the tasks will find one.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use al_workspace::DoctorReport;

const RELEASES: &str = "https://github.com/Brad-Fullwood/al.language.zed/releases";

/// The title of the code action and of the button on the notice.
pub(crate) const DOCTOR: &str = "AL: Doctor";

/// The longest the login shell may take to answer. Its start files run first.
#[cfg(unix)]
const SHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Where a task would find `al-explorer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExplorerOnPath {
    At(PathBuf),
    /// Only this shell's start files put it on `PATH`.
    ThroughShell(String),
    Missing,
}

/// Look where a task looks: on the `PATH` Zed gave this server, which is the
/// one it gives a task, then through the user's shell, which runs the task and
/// can extend `PATH` in its start files.
pub(crate) async fn find_explorer() -> ExplorerOnPath {
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(found) = search(&path, &executable_names()) {
        return ExplorerOnPath::At(found);
    }
    #[cfg(unix)]
    if let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) {
        if shell_finds_explorer(&shell).await {
            return ExplorerOnPath::ThroughShell(shell.to_string_lossy().into_owned());
        }
    }
    ExplorerOnPath::Missing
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
        .filter(|extension| !extension.is_empty())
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
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// `command -v` is in POSIX shells and in fish. The shell is started as a
/// login and interactive one, as Zed does, so every start file is read.
#[cfg(unix)]
async fn shell_finds_explorer(shell: &OsStr) -> bool {
    let mut command = tokio::process::Command::new(shell);
    command
        .args(["-l", "-i", "-c", "command -v al-explorer"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    // An interactive shell takes over the terminal of its session. In a session
    // of its own it has none to take.
    // SAFETY: `setsid` is async-signal-safe and allocates nothing.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    matches!(
        tokio::time::timeout(SHELL_TIMEOUT, child.wait()).await,
        Ok(Ok(status)) if status.success()
    )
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
        "The AL tasks and the run buttons beside tests need al-explorer on PATH, and it is not \
         there. {} The code action \"{DOCTOR}\" in an AL file repeats this check.",
        install_instruction()
    )
}

/// What `AL: Doctor` shows.
pub(crate) fn doctor_text(
    report: &DoctorReport,
    server: &Path,
    explorer: &ExplorerOnPath,
) -> String {
    let mut lines = vec![DOCTOR.to_string(), String::new()];
    let mut line = |ok: bool, text: String| {
        lines.push(format!("{} {text}", if ok { "[OK]" } else { "[!!]" }));
    };
    line(
        true,
        format!(
            "Language server {}, {}",
            al_protocol::identity::DAEMON_VERSION,
            server.display()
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
        ExplorerOnPath::At(path) => line(
            true,
            format!("al-explorer for tasks and run buttons, {}", path.display()),
        ),
        ExplorerOnPath::ThroughShell(shell) => line(
            true,
            format!("al-explorer for tasks and run buttons, on the PATH {shell} sets"),
        ),
        ExplorerOnPath::Missing => line(
            false,
            format!(
                "al-explorer is not on PATH, so AL tasks and the run buttons beside tests end \
                 with \"command not found\". {}",
                install_instruction()
            ),
        ),
    }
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
        let text = doctor_text(&report, Path::new("al-lsp"), &ExplorerOnPath::Missing);
        assert!(text.contains("[info] Different environmentName."));
    }

    #[test]
    fn the_report_names_what_is_missing_and_what_is_there() {
        let server = Path::new("managed/al-lsp");
        let missing = doctor_text(&report(), server, &ExplorerOnPath::Missing);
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

        let found = ExplorerOnPath::At(PathBuf::from("bin/al-explorer"));
        let found = doctor_text(&report(), server, &found);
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
