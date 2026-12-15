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
        LspClient::spawn_with_env(project, false, &env)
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

fn notices(client: &mut LspClient) -> Vec<String> {
    client
        .drain_notifications()
        .into_iter()
        .filter(|(method, _)| method.starts_with("window/showMessage"))
        .filter_map(|(_, params)| params["message"].as_str().map(str::to_string))
        .filter(|message| message.contains("al-explorer"))
        .collect()
}

/// The notices shown until `wait` is over, or until one came and no other
/// followed in a second. The doctor command answers the server's questions.
async fn wait_for_notices(client: &mut LspClient, wait: Duration) -> Vec<String> {
    let end = Instant::now() + wait;
    let mut seen = Vec::new();
    while Instant::now() < end && seen.is_empty() {
        doctor(client).await;
        seen.extend(notices(client));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !seen.is_empty() {
        tokio::time::sleep(Duration::from_secs(1)).await;
        seen.extend(notices(client));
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

fn al_data_folder(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/al-lsp")
    } else {
        home.join("data/al-lsp")
    }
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
        client
            .execute_command_answering_requests("al.getStatus", json!([]))
            .await
            .expect("run al.getStatus");
        let opened = client
            .drain_notifications()
            .into_iter()
            .any(|(method, params)| {
                method == "window/showDocument"
                    && params["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.contains("/reports/doctor-"))
            });
        if opened {
            break;
        }
        assert!(Instant::now() < end, "the report did not open");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    client.shutdown().await;
}

#[tokio::test]
async fn an_installed_al_explorer_is_reported_and_not_announced() {
    let profile = Profile::new();
    let shell = profile.script("sh-without", "exit 127");
    let installed = profile.script("bin/al-explorer", "exit 0");
    let mut client = profile.server(&profile.project("one"), &shell).await;
    let shown = wait_for_notices(&mut client, Duration::from_secs(3)).await;
    assert!(shown.is_empty(), "{shown:?}");
    let report = doctor(&mut client).await;
    let expected = format!(
        "[OK] al-explorer for tasks and run buttons, {}",
        installed.display()
    );
    assert!(report.contains(&expected), "{report}");
    client.shutdown().await;
}

/// A desktop start gives Zed a short `PATH`, and a task still finds what the
/// start files of the user's shell add.
#[tokio::test]
async fn an_al_explorer_only_the_shell_finds_is_not_announced() {
    let profile = Profile::new();
    let shell = profile.script(
        "fish",
        r#"case "$*" in "-l -i -c command -v al-explorer") exit 0;; esac; exit 1"#,
    );
    let mut client = profile.server(&profile.project("one"), &shell).await;
    let shown = wait_for_notices(&mut client, Duration::from_secs(3)).await;
    assert!(shown.is_empty(), "{shown:?}");
    let report = doctor(&mut client).await;
    assert!(
        report.contains("[OK] al-explorer") && report.contains("/fish sets"),
        "{report}"
    );
    client.shutdown().await;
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
