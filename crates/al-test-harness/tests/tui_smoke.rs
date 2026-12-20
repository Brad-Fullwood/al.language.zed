//! Black-box smoke test for the `al-explorer` TUI. Spawns it in a real PTY,
//! lets the object browser load from the daemon, renders the terminal output
//! with a vt100 parser, and asserts the fixture objects appear on screen.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

#[cfg(unix)]
use al_test_harness::track_project_daemon;
use al_test_harness::{al_explorer_binary, test_project_dir};

const ROWS: u16 = 44;
const COLS: u16 = 120;

/// The TUI in a PTY of its own.
struct Tui {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: thread::JoinHandle<()>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Tui {
    fn start(project: &Path) -> Self {
        Self::start_with_args(project, &[])
    }

    fn start_with_args(project: &Path, args: &[&str]) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let mut cmd = CommandBuilder::new(al_explorer_binary());
        cmd.args(args);
        cmd.cwd(project);
        cmd.env("TERM", "xterm-256color");
        let child = pair
            .slave
            .spawn_command(cmd)
            .expect("spawn al-explorer TUI");
        drop(pair.slave); // so the reader sees EOF once the child exits

        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        let writer = pair.master.take_writer().expect("take writer");

        // Drain the PTY on a background thread until EOF.
        let output = Arc::new(Mutex::new(Vec::<u8>::new()));
        let output_thread = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => output_thread.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
        });
        Self {
            child,
            writer,
            output,
            reader,
            _master: pair.master,
        }
    }

    fn send(&mut self, keys: &[u8]) {
        let _ = self.writer.write_all(keys);
        let _ = self.writer.flush();
    }

    /// Re-render the accumulated stream *while still in the alternate screen*
    /// (al-explorer emits "leave alternate screen" on quit, which restores the
    /// empty primary buffer). A fixed sleep is flaky because daemon cold-start
    /// time varies.
    fn screen(&self) -> String {
        let bytes = self.output.lock().unwrap().clone();
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        parser.process(&bytes);
        parser.screen().contents()
    }

    /// Render before sleeping and poll finely against one wall-clock deadline:
    /// a fast start returns in milliseconds and a slow one still gets the whole
    /// budget. Sleeping two seconds before the first render cost that long even
    /// when the TUI was already up, and a fixed number of two-second tries made
    /// the budget depend on the granularity.
    fn poll(&self, ready: &dyn Fn(&str) -> bool, budget: Duration) -> String {
        let deadline = Instant::now() + budget;
        loop {
            let screen = self.screen();
            if ready(&screen) || Instant::now() >= deadline {
                return screen;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn finish(mut self) {
        let _ = self.child.kill();
        let _ = self.reader.join();
    }
}

/// The shipped comparison tasks have no path argument. Run the task in a
/// terminal, give it a real package and check that it detects a removed object.
#[cfg(unix)]
#[test]
fn comparison_tasks_accept_a_baseline_in_the_terminal() {
    let project = tempfile::Builder::new()
        .prefix("AL app ")
        .tempdir()
        .unwrap();
    let root = project.path();
    std::fs::copy(test_project_dir().join("app.json"), root.join("app.json")).unwrap();
    let source = root.join("Public API.al");
    std::fs::write(&source, r#"codeunit 50100 "Earlier API" {}"#).unwrap();
    let baseline = "Earlier build.app";
    let packed = std::process::Command::new(al_explorer_binary())
        .args(["pack-native", "--out", baseline])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(packed.status.success(), "{packed:?}");
    std::fs::write(&source, r#"codeunit 50101 "Current API" {}"#).unwrap();
    track_project_daemon(root);

    let tasks: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../../../languages/al/tasks.json")).unwrap();
    for (label, answer) in [
        ("AL: Breaking API Changes", baseline.to_owned()),
        ("AL: Upgrade Analysis Report", format!(r#""{baseline}""#)),
    ] {
        let task = tasks.iter().find(|t| t["label"] == label).unwrap();
        assert_eq!(task["command"], "al-explorer");
        let args: Vec<_> = task["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let noninteractive = std::process::Command::new(al_explorer_binary())
            .args(&args)
            .arg("--json")
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(noninteractive.status.code(), Some(1), "{noninteractive:?}");
        let value: serde_json::Value = serde_json::from_slice(&noninteractive.stdout).unwrap();
        assert_eq!(value["evaluated"], false, "{value}");

        let paged = std::process::Command::new(al_explorer_binary())
            .args(&args)
            .args(["--baseline-app", baseline, "--limit", "0", "--compact"])
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(paged.status.code(), Some(1), "{paged:?}");
        let page: serde_json::Value = serde_json::from_slice(&paged.stdout).unwrap();
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["items"], serde_json::json!([]), "{page}");

        let mut tty = Tui::start_with_args(root, &args);
        let prompt = tty.poll(
            &|text| text.contains(".app") || text.contains("Not evaluated"),
            Duration::from_secs(10),
        );
        assert!(prompt.contains(".app"), "{label}: {prompt}");
        tty.send(format!("{answer}\n").as_bytes());
        let screen = tty.poll(
            &|text| text.contains("Earlier API") || text.contains("Error:"),
            Duration::from_secs(30),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = tty.child.try_wait().unwrap() {
                break Some(status.exit_code());
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(25));
        };
        tty.finish();
        assert!(screen.contains("Earlier API"), "{label}: {screen}");
        assert_eq!(status, Some(1), "{label}: {screen}");
    }
}

#[test]
fn tui_object_browser_lists_fixture_objects() {
    assert_browser_lists_objects(&test_project_dir());
}

#[test]
fn object_browser_resolves_the_app_above_a_source_directory() {
    let root = test_project_dir();
    assert_browser_lists_objects(&root.join("src"));
}

fn assert_browser_lists_objects(start: &Path) {
    let mut tui = Tui::start(start);

    // A fresh daemon labels the local package `(workspace)`, while a daemon
    // reused by the full suite can expose it as `workspace`. Runtime sorts
    // first in the latter case, so inspect the actual selection before moving.
    //
    // Wait for the `>>` marker rather than for the package name: the name is
    // painted before the TUI starts reading input, and a Down sent in that
    // window is dropped.
    let mut screen = tui.poll(
        &|screen: &str| screen.contains(">> "),
        Duration::from_secs(30),
    );
    if screen.contains(">> Runtime") {
        let down = b"\x1b[B";
        for _ in 0..2 {
            tui.send(down);
            thread::sleep(Duration::from_millis(400));
        }
    }

    // Wait for a workspace object's details to render, regardless of which
    // object-kind tab is active or which workspace label the daemon supplied.
    let details_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        screen = tui.screen();
        if screen.contains("Package: workspace")
            || screen.contains("Package: (workspace)")
            || Instant::now() >= details_deadline
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    // Quit cleanly: al-explorer treats Ctrl-C (0x03) as "quit" in raw mode.
    tui.send(&[0x03]);
    thread::sleep(Duration::from_millis(800));
    tui.finish();

    assert!(
        screen.contains("Objects"),
        "TUI mode bar not rendered (TUI may not have started).\n--- screen ---\n{screen}"
    );
    assert!(
        screen.contains("Package: workspace") || screen.contains("Package: (workspace)"),
        "TUI did not render a workspace object after selecting the workspace package.\n--- screen ---\n{screen}"
    );
    assert!(
        screen.contains("Source: workspace source"),
        "TUI did not render the selected object's source provenance.\n--- screen ---\n{screen}"
    );
}

/// The daemon is stopped with SIGSTOP once the lookups are warm, so the
/// requests typed after that get no answer at all.
#[cfg(unix)]
#[test]
fn tui_quits_at_once_while_a_lookup_waits_for_the_daemon() {
    let project = tempfile::tempdir().expect("project");
    std::fs::write(
        project.path().join("app.json"),
        r#"{"id":"4b1f7b1e-52a5-4a0c-9d43-2f4c3f4f6b7e","name":"Quit","publisher":"Test",
            "version":"1.0.0.0","runtime":"14.0"}"#,
    )
    .expect("app.json");
    std::fs::write(
        project.path().join("Publisher.al"),
        "codeunit 50100 Publisher\n{\n    [IntegrationEvent(false, false)]\n    \
         procedure OnFoo()\n    begin\n    end;\n}\n",
    )
    .expect("codeunit");
    track_project_daemon(project.path());

    let mut tui = Tui::start(project.path());
    let screen = tui.poll(&|screen| screen.contains(">> "), Duration::from_secs(30));
    assert!(screen.contains(">> "), "the TUI did not start:\n{screen}");
    tui.send(b"\x1b2On");
    let found = |screen: &str| screen.contains("Publisher") && screen.contains("OnFoo");
    let screen = tui.poll(&found, Duration::from_secs(15));
    assert!(found(&screen), "no suggestion for On:\n{screen}");

    let status = al_protocol::DaemonClient::connect_existing(project.path())
        .and_then(|mut client| client.request("status", None))
        .expect("daemon status");
    let pid = i32::try_from(status["pid"].as_i64().expect("pid")).expect("pid");
    let signal = |signal| {
        // SAFETY: `kill` takes two integers and touches nothing this process owns.
        unsafe { libc::kill(pid, signal) }
    };

    assert_eq!(signal(libc::SIGSTOP), 0);
    let sent = Instant::now();
    tui.send(b"FooFooFooFooFooF\x03");
    let deadline = sent + Duration::from_secs(5);
    let mut exited = None;
    while exited.is_none() && Instant::now() < deadline {
        if tui.child.try_wait().expect("wait for the TUI").is_some() {
            exited = Some(sent.elapsed());
        }
        thread::sleep(Duration::from_millis(2));
    }
    // The daemon may be gone: closing the terminal hangs up a stopped process.
    signal(libc::SIGCONT);
    tui.finish();
    let exited = exited.expect("the TUI waited for the stopped daemon");
    assert!(exited < Duration::from_secs(2), "quitting took {exited:?}");
}
