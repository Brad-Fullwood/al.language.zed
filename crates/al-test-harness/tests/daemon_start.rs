//! How a client waits for a daemon it starts: a slow one, one that exits, one
//! that opens nothing, and one that is already running.
//!
//! `al-explorer` starts the `al-lsp` beside itself, so each test puts a copy of
//! it in a private directory next to a script that stands in for `al-lsp`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use al_test_harness::{al_explorer_binary, al_lsp_binary};

struct Install {
    /// Holds the project, the copy of `al-explorer` and the script.
    dir: tempfile::TempDir,
    /// Unix socket paths are capped near 104 bytes, so this is short and under `/tmp`.
    runtime: PathBuf,
}

impl Install {
    /// `script` is what `al-lsp daemon` runs. `$REAL` is the real `al-lsp`.
    fn new(tag: &str, script: &str) -> Self {
        let explorer = al_explorer_binary();
        let dir = tempfile::tempdir_in(explorer.parent().expect("the binary has a directory"))
            .expect("create an install directory");
        let install = Self {
            runtime: PathBuf::from(format!("/tmp/al-ds-{}-{tag}", std::process::id())),
            dir,
        };
        std::fs::create_dir_all(install.runtime.join("al-lsp")).expect("create a runtime dir");
        std::fs::create_dir_all(install.project()).expect("create a project dir");
        std::fs::write(
            install.project().join("app.json"),
            r#"{"id":"5b1f5c3e-64a5-4ff1-9c8e-0d8a6e4d7b21","name":"Start","publisher":"Test",
               "version":"1.0.0.0","platform":"26.0.0.0","runtime":"15.0"}"#,
        )
        .expect("write app.json");
        std::fs::hard_link(explorer, install.dir.path().join("al-explorer"))
            .expect("link al-explorer");
        install.set_daemon(script);
        install
    }

    fn project(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    fn starts_file(&self) -> PathBuf {
        self.dir.path().join("starts")
    }

    fn data_dir(&self) -> PathBuf {
        self.runtime.join("other data")
    }

    fn set_daemon(&self, script: &str) {
        let path = self.dir.path().join("al-lsp");
        // A new file each time: a running script must not see its text change.
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nREAL='{}'\n[ \"$1\" = daemon ] || exec \"$REAL\" \"$@\"\n\
                 echo $$ >> '{}'\n{script}\n",
                al_lsp_binary().display(),
                self.starts_file().display()
            ),
        )
        .expect("write the al-lsp script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make the script executable");
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> (Output, Duration) {
        let started = Instant::now();
        let output = self.command(env).args(args).output();
        (output.expect("run al-explorer"), started.elapsed())
    }

    fn command(&self, env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(self.dir.path().join("al-explorer"));
        command
            .current_dir(self.project())
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_DATA_HOME", self.data_dir())
            .env("XDG_CACHE_HOME", self.runtime.join("cache"))
            .env("XDG_CONFIG_HOME", self.runtime.join("config"))
            .env("AL_DAEMON_IDLE_SECS", "60")
            // The script is not the build the daemon reports.
            .env("AL_ALLOW_MISMATCHED_DAEMON", "1")
            .env_remove("AL_REQUEST_TIMEOUT_MS")
            .env_remove("AL_DAEMON_START_TIMEOUT_MS")
            .envs(env.iter().copied());
        command
    }

    /// The process ids of the daemons started so far, in order.
    fn started_pids(&self) -> Vec<u32> {
        std::fs::read_to_string(self.starts_file())
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().expect("a process id"))
            .collect()
    }

    fn lock_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.runtime.join("al-lsp"))
            .expect("list the runtime dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
            .collect()
    }

    fn endpoint(&self) -> PathBuf {
        al_protocol::socket_path_with_runtime_dir(
            &self.project(),
            self.runtime.to_string_lossy().as_ref(),
        )
        .expect("the private runtime directory is valid")
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = self.run(&["daemon-shutdown"], &[]);
        for pid in self.started_pids() {
            if is_running(pid) {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

fn is_running(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn names_the_log(install: &Install, text: &str) -> bool {
    // macOS has one data directory per home folder and reads no XDG variable.
    let log = if cfg!(target_os = "macos") {
        PathBuf::from("Library/Application Support/al-lsp/logs/al-lsp.log")
    } else {
        install.data_dir().join("al-lsp/logs/al-lsp.log")
    };
    text.contains(log.to_string_lossy().as_ref())
}

/// The seconds in "after 0.7s".
fn seconds_waited(text: &str) -> Option<f64> {
    let (number, _) = text.split_once(" after ")?.1.split_once('s')?;
    number.parse().ok()
}

/// The wait was fifty tries 100 ms apart, so a daemon that took six seconds to
/// open its endpoint failed the command that started it.
#[test]
fn a_daemon_that_is_slow_to_open_its_endpoint_is_waited_for() {
    let install = Install::new("slow", "sleep 6\nexec \"$REAL\" \"$@\"");
    let (output, _) = install.run(&["diag"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(install.started_pids().len(), 1);

    // The next command connects to that daemon.
    let (output, elapsed) = install.run(&["diag"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(install.started_pids().len(), 1, "a second daemon started");
    assert!(
        elapsed < Duration::from_secs(5),
        "a running daemon took {elapsed:?} to reach"
    );
}

#[test]
fn a_daemon_that_opens_nothing_is_stopped_at_the_allowance_and_a_retry_starts_one() {
    let install = Install::new("hang", "exec sleep 300");
    let (output, elapsed) = install.run(&["diag"], &[("AL_DAEMON_START_TIMEOUT_MS", "700")]);
    let text = stderr(&output);
    assert!(!output.status.success());
    assert!(
        elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(15),
        "waited {elapsed:?}"
    );
    assert!(
        text.contains(install.endpoint().to_string_lossy().as_ref()),
        "the message names the endpoint: {text}"
    );
    assert!(names_the_log(&install, &text), "{text}");
    assert!(text.contains("AL_DAEMON_START_TIMEOUT_MS"), "{text}");
    assert!(
        seconds_waited(&text).is_some_and(|waited| waited >= 0.7),
        "the message gives the time waited: {text}"
    );
    let first = install.started_pids();
    assert_eq!(first.len(), 1);
    assert!(!is_running(first[0]), "the silent daemon was left running");
    assert_eq!(install.lock_files(), Vec::<PathBuf>::new());

    install.set_daemon("exec \"$REAL\" \"$@\"");
    let (output, _) = install.run(&["diag"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(install.started_pids().len(), 2, "one daemon per start");
}

#[test]
fn the_start_wait_ends_at_the_time_limit_of_the_command() {
    let install = Install::new("budget", "exec sleep 300");
    for (args, env) in [
        (&["diag", "--timeout-ms", "600"][..], &[][..]),
        (&["diag"][..], &[("AL_REQUEST_TIMEOUT_MS", "600")][..]),
    ] {
        let (output, elapsed) = install.run(args, env);
        let text = stderr(&output);
        assert!(!output.status.success());
        assert!(elapsed < Duration::from_secs(15), "waited {elapsed:?}");
        assert!(text.contains("--timeout-ms"), "{text}");
    }
}

#[test]
fn a_daemon_that_exits_is_reported_at_once_with_its_reason() {
    let install = Install::new("exit", "echo 'the project could not be read' >&2\nexit 4");
    let (output, elapsed) = install.run(&["diag"], &[]);
    let text = stderr(&output);
    assert!(!output.status.success());
    assert!(text.contains("the project could not be read"), "{text}");
    assert!(elapsed < Duration::from_secs(15), "waited {elapsed:?}");
    assert_eq!(install.lock_files(), Vec::<PathBuf>::new());

    install.set_daemon("exit 4");
    let (output, _) = install.run(&["diag"], &[]);
    let text = stderr(&output);
    assert!(names_the_log(&install, &text), "{text}");
}

/// Commands started together share one daemon. Those that find another one
/// starting it wait for the same endpoint.
#[test]
fn commands_started_together_start_one_daemon() {
    let install = Install::new("together", "sleep 1\nexec \"$REAL\" \"$@\"");
    std::thread::scope(|scope| {
        let runs: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| install.run(&["diag"], &[]).0))
            .collect();
        for run in runs {
            let output = run.join().expect("the command ran");
            assert!(output.status.success(), "{}", stderr(&output));
        }
    });
    assert_eq!(install.started_pids().len(), 1);
}

/// Closing a terminal sends a hangup to the process group in front of it. The
/// daemon was in the group of the command that started it.
#[test]
fn a_hangup_of_the_terminal_leaves_the_daemon_running() {
    use std::os::unix::process::CommandExt;

    let install = Install::new("hangup", "exec \"$REAL\" \"$@\"");
    let mut client = install
        .command(&[])
        .arg("diag")
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("run al-explorer");
    let group = client.id();
    assert!(client.wait().expect("the command ended").success());
    let daemon = install.started_pids()[0];
    let hangup = Command::new("sh")
        .args(["-c", &format!("kill -HUP -- -{group}")])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill");
    std::thread::sleep(Duration::from_millis(300));

    assert!(is_running(daemon), "the daemon stopped with the terminal");
    assert!(
        !hangup.success(),
        "a process of the command's group was still there to be hung up"
    );
}

/// Starting a debug session needs the deepest stack of all daemon requests. It
/// overflowed the 2 MiB thread stack of an unoptimised build, which ended the
/// daemon before it opened a connection.
#[test]
fn a_debug_start_that_cannot_connect_leaves_the_daemon_running() {
    let install = Install::new("debug", "exec \"$REAL\" \"$@\"");
    let config = install.project().join(".vscode");
    std::fs::create_dir_all(&config).expect("create .vscode");
    std::fs::write(
        config.join("launch.json"),
        r#"{"version":"0.2.0","configurations":[{"name":"Local","type":"al","request":"launch",
            "environmentType":"OnPrem","server":"http://127.0.0.1","port":9,"serverInstance":"BC",
            "authentication":"MicrosoftEntraID","launchBrowser":false}]}"#,
    )
    .expect("write launch.json");

    let (output, _) = install.run(&["trust", "--show", "--json"], &[]);
    let shown: serde_json::Value = serde_json::from_slice(&output.stdout).expect("trust JSON");
    let digest = shown["digest"].as_str().expect("the digest");
    let root = install.project().display().to_string();
    let (output, _) = install.run(
        &["trust", "--yes", "--root", &root, "--digest", digest],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let (output, _) = install.run(&["debug", "start"], &[("BC_ACCESS_TOKEN", "not-a-token")]);
    let error = stderr(&output);
    assert!(!output.status.success(), "{error}");
    assert!(error.contains("metadata"), "{error}");

    let (output, _) = install.run(&["diag"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(install.started_pids().len(), 1, "the daemon ended");
}
