//! What a new user gets from the server alone: one notice that `al-explorer`
//! is missing, and the doctor report that says how to install it.
//!
//! Each test gives the server a home folder of its own, so it reads and writes
//! no marker of the person running it. Windows takes those folders from the
//! system, so the lookup there has unit tests in `al-lsp`.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use al_test_harness::LspClient;
use serde_json::{json, Value};

const OBJECT: &str = "codeunit 50100 \"First Check\"\n{\n}\n";

struct Profile {
    dir: tempfile::TempDir,
}

impl Profile {
    fn new() -> Self {
        let profile = Self {
            dir: tempfile::tempdir().expect("create a home folder"),
        };
        std::fs::create_dir(profile.bin()).expect("create a bin folder");
        profile
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// Write an executable shell script and return its path.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write a script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
        path
    }

    fn project(&self, name: &str) -> PathBuf {
        let project = self.dir.path().join(name);
        std::fs::create_dir_all(&project).expect("create a project");
        std::fs::write(
            project.join("app.json"),
            r#"{"id":"0d0c6f5e-7d0f-4c38-9a52-5a8a7c1de0b4","name":"First","publisher":"Test",
               "version":"1.0.0.0","platform":"26.0.0.0","runtime":"15.0"}"#,
        )
        .expect("write app.json");
        std::fs::write(project.join("First.al"), OBJECT).expect("write an object");
        project
    }

    /// A server in this profile, with only its `bin` folder on `PATH`.
    async fn server(&self, project: &Path, shell: &Path) -> LspClient {
        let home = self.dir.path();
        let bin = self.bin();
        let folders = ["data", "cache", "config"].map(|name| home.join(name));
        let env: [(&str, &OsStr); 6] = [
            ("HOME", home.as_os_str()),
            ("XDG_DATA_HOME", folders[0].as_os_str()),
            ("XDG_CACHE_HOME", folders[1].as_os_str()),
            ("XDG_CONFIG_HOME", folders[2].as_os_str()),
            ("PATH", bin.as_os_str()),
            ("SHELL", shell.as_os_str()),
        ];
        LspClient::spawn_without_index_wait(project, false, &env)
            .await
            .expect("start al-lsp")
    }
}

async fn doctor(client: &mut LspClient) -> String {
    let answer = client
        .execute_command_answering_requests("al.doctor", json!([]))
        .await
        .expect("run al.doctor");
    let path = answer["path"].as_str().expect("the report has a path");
    std::fs::read_to_string(path).expect("read the report")
}

/// Listen for the actual notification, then allow one second for a
/// duplicate. Running Doctor while waiting would itself open a report.
async fn wait_for_notices(client: &mut LspClient, wait: Duration) -> Vec<String> {
    let mut end = Instant::now() + wait;
    let mut seen = Vec::new();
    while let Some(remaining) = end.checked_duration_since(Instant::now()) {
        let Some((method, params)) = client.next_notification(remaining).await else {
            break;
        };
        if !method.starts_with("window/showMessage") {
            continue;
        }
        if let Some(text) = params["message"]
            .as_str()
            .filter(|s| s.contains("al-explorer"))
        {
            if seen.is_empty() {
                end = Instant::now() + Duration::from_secs(1);
            }
            seen.push(text.to_owned());
        }
    }
    seen
}

#[tokio::test]
async fn a_missing_al_explorer_is_announced_once_for_all_worktrees() {
    let profile = Profile::new();
    let shell = profile.script("sh-without", "exit 127");
    let mut first = profile.server(&profile.project("one"), &shell).await;
    let shown = wait_for_notices(&mut first, Duration::from_secs(30)).await;
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("/releases"), "{}", shown[0]);
    assert!(shown[0].contains("AL: Doctor"), "{}", shown[0]);

    // The settings question is asked first and answered before the notice.
    let markers = al_data_folder(profile.dir.path());
    assert!(markers.join(".settings-prompt-shown").exists());

    let mut second = profile.server(&profile.project("two"), &shell).await;
    let again = wait_for_notices(&mut second, Duration::from_secs(3)).await;
    assert!(again.is_empty(), "{again:?}");

    let reports = [doctor(&mut first).await, doctor(&mut second).await];
    for report in &reports {
        assert!(
            report.contains("[!!] al-explorer is not on PATH"),
            "{report}"
        );
    }
    assert!(reports[0].contains("/one,") || reports[0].contains("/one\n"));
    assert!(reports[1].contains("/two,") || reports[1].contains("/two\n"));
    first.shutdown().await;
    second.shutdown().await;
}

/// The server reads `XDG_DATA_HOME` on every system.
fn al_data_folder(home: &Path) -> PathBuf {
    home.join("data/al-lsp")
}

/// The button of the notice opens the report. Zed keeps a message that has one
/// and takes one without after five seconds.
#[tokio::test]
async fn the_notice_opens_the_report() {
    let profile = Profile::new();
    let shell = profile.script("sh-without", "exit 127");
    let mut client = profile.server(&profile.project("one"), &shell).await;
    let end = Instant::now() + Duration::from_secs(30);
    client.press("AL: Doctor");
    loop {
        let (method, params) = client
            .next_notification(end.saturating_duration_since(Instant::now()))
            .await
            .expect("the requested report did not open");
        if method != "window/showDocument" {
            continue;
        }
        let url = url::Url::parse(params["uri"].as_str().unwrap()).expect("report URI");
        let path = url.to_file_path().expect("local report");
        assert!(path.starts_with(profile.dir.path()), "{}", path.display());
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("doctor-"));
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("al-explorer is not on PATH"));
        assert_eq!(params["takeFocus"], true);
        break;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn an_installed_al_explorer_is_reported_and_not_announced() {
    let profile = Profile::new();
    let shell = profile.script("sh-without", "exit 127");
    let installed = profile.script("bin/al-explorer", r#": > "$HOME/cli-ran""#);
    let mut client = profile.server(&profile.project("one"), &shell).await;
    let shown = wait_for_notices(&mut client, Duration::from_secs(3)).await;
    assert!(shown.is_empty(), "{shown:?}");
    let report = doctor(&mut client).await;
    let expected = format!(
        "[OK] al-explorer on the server PATH, {}",
        installed.display()
    );
    assert!(report.contains(&expected), "{report}");
    assert!(report.contains("--check-task-cli"), "{report}");
    client.shutdown().await;
    assert!(!profile.dir.path().join("cli-ran").exists());
}

#[tokio::test]
async fn startup_and_doctor_do_not_run_shell_start_files() {
    let profile = Profile::new();
    let shell = profile.script("fish", r#": > "$HOME/shell-ran""#);
    let mut client = profile.server(&profile.project("one"), &shell).await;
    let report = doctor(&mut client).await;
    client.shutdown().await;
    assert!(!profile.dir.path().join("shell-ran").exists());
    assert!(report.contains("--check-task-cli"), "{report}");
}

/// The task shell, not the editor process, adds the CLI directory to PATH.
/// Give the check an absolute server path, as shown by the Doctor code action.
fn task_check(shim: Option<&str>) -> String {
    let profile = Profile::new();
    let home = profile.dir.path();
    let bin = home.join("task bin");
    std::fs::create_dir(&bin).unwrap();
    if let Some(body) = shim {
        // A different installation is visible to the editor before the task
        // shell prepends its own directory.
        profile.script("bin/al-explorer", "echo 'al-explorer 0.0.1'");
        profile.script(
            "task bin/al-explorer",
            &format!(
                r#"[ "$#" = 1 ] && [ "$1" = --version ] || exit 99
{body}"#
            ),
        );
    }
    let text = run_task_check(&profile, &bin);
    if shim.is_some() {
        assert!(
            text.contains(&bin.join("al-explorer").display().to_string()),
            "{text}"
        );
    }
    text
}

fn run_task_check(profile: &Profile, bin: &Path) -> String {
    let home = profile.dir.path();
    let result = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"PATH="$2:$PATH" exec "$1" --check-task-cli"#,
            "task",
        ])
        .arg(al_test_harness::al_lsp_binary())
        .arg(bin)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("TOKIO_WORKER_THREADS", "1")
        .env("PATH", profile.bin())
        .output()
        .unwrap();
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(result.status.success(), "{text}");
    assert!(
        text.contains(&format!(
            "Expected release: {}",
            al_protocol::identity::DAEMON_VERSION
        )),
        "{text}"
    );
    assert!(!text.contains("private"), "{text}");
    text
}

#[test]
fn task_cli_skips_a_program_only_other_users_can_execute() {
    let profile = Profile::new();
    let first = profile.script("al-explorer", "echo 'al-explorer 0.1.0'");
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o655)).unwrap();
    let second = profile.script("bin/al-explorer", "echo 'al-explorer 0.2.0'");
    // A privileged test runner may still be able to execute the first file.
    let (expected, version) = match std::process::Command::new(&first).env_clear().output() {
        Ok(_) => (first, "0.1.0"),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => (second, "0.2.0"),
        Err(e) => panic!("unexpected execution error: {e}"),
    };
    let report = run_task_check(&profile, profile.dir.path());
    let expected = format!("Task CLI: {}\nal-explorer {version} ", expected.display());
    assert!(report.contains(&expected), "{report}");
}

#[test]
fn task_cli_reports_matching_and_older_releases() {
    let version = al_protocol::identity::DAEMON_VERSION;
    let report = task_check(Some(&format!("echo 'al-explorer {version}'")));
    assert!(
        report.contains("matches") && report.contains(&format!("al-explorer {version}")),
        "{report}"
    );
    let report = task_check(Some("echo 'al-explorer 0.1.0'"));
    assert!(
        report.contains("older") && report.contains("al-explorer 0.1.0"),
        "{report}"
    );
    assert!(report.contains("advisory"), "{report}");
    let report = task_check(Some("echo 'al-explorer 10.0.0'"));
    assert!(report.contains("newer"), "{report}");
}

#[test]
fn task_cli_distinguishes_missing_legacy_and_unrecognised_output() {
    assert!(task_check(None).contains("not found"));
    for shim in [
        "echo 'private: unsupported --version' >&2; exit 2",
        "echo 'private'",
        "echo 'al-explorer 0.1.0'; exit 2",
        "echo 'al-explorer 0.1.0'; echo private",
        "printf '%1000s' private",
    ] {
        assert!(task_check(Some(shim)).contains("version unavailable"));
    }
}

#[test]
fn task_cli_bounds_a_hung_version_check() {
    let report = task_check(Some("exec /bin/sleep 30"));
    assert!(report.contains("timed out"), "{report}");
}

#[cfg(target_os = "linux")]
#[test]
fn task_cli_stops_a_wrappers_helper_on_timeout() {
    let profile = Profile::new();
    profile.script(
        "al-explorer",
        r#"/bin/sleep 9 & echo $! > "$HOME/helper"; wait"#,
    );
    let report = run_task_check(&profile, profile.dir.path());
    assert!(report.contains("timed out"), "{report}");
    let pid = std::fs::read_to_string(profile.dir.path().join("helper")).unwrap();
    let status = format!("/proc/{}/status", pid.trim());
    // The system's reaper may not yet have collected the orphan.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match std::fs::read_to_string(&status) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Ok(text) if text.lines().any(|line| line.starts_with("State:\tZ")) => return,
            Err(e) => panic!("cannot inspect helper: {e}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "helper still running");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
async fn the_doctor_is_a_code_action_of_an_al_file() {
    let profile = Profile::new();
    let shell = profile.script("sh-without", "exit 127");
    let mut client = profile.server(&profile.project("one"), &shell).await;
    client.open_file("First.al", OBJECT).await;
    let actions = client.code_actions("First.al", 0, 0).await;
    let commands: Vec<&Value> = actions
        .iter()
        .map(|action| &action["command"]["command"])
        .collect();
    assert!(commands.contains(&&json!("al.doctor")), "{commands:?}");
    client.shutdown().await;
}
