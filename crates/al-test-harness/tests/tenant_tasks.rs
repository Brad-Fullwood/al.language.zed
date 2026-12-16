//! The shipped tasks that connect to a Business Central cloud tenant, run as
//! Zed runs them: the arguments of `languages/al/tasks.json` in a terminal.
//!
//! Nothing here leaves the machine. The environment carries a made up access
//! token of another tenant, which is refused before the first request, and a
//! proxy on localhost takes the place of the sign-in host.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use al_test_harness::al_explorer_binary;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

const DEMO: &str = "11111111-2222-4333-8444-555555555555";
const CUSTOMER: &str = "22222222-3333-4444-8555-666666666666";
/// In the registry, and in no launch configuration.
const OTHER: &str = "33333333-4444-4555-8666-777777777777";
/// `{"tid":"99999999-9999-4999-8999-999999999999"}` as the payload.
const FOREIGN_TOKEN: &str =
    "e30.eyJ0aWQiOiI5OTk5OTk5OS05OTk5LTQ5OTktODk5OS05OTk5OTk5OTk5OTkifQ.sig";
const FOREIGN_TENANT: &str = "99999999-9999-4999-8999-999999999999";

const ASKS_TENANT: &str = "Tenant GUID";
const ASKS_PURPOSE: &str = "customer issue";

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// A project whose two launch configurations name `tenant`, and a registry
    /// of one demo and one customer tenant.
    fn new(tenant: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // Unix socket paths are capped near 104 bytes, so this is short.
        let root = PathBuf::from(format!(
            "/tmp/al-tt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        for dir in ["run", "project/.vscode"] {
            std::fs::create_dir_all(root.join(dir)).expect("create a sandbox directory");
        }
        std::fs::set_permissions(root.join("run"), std::fs::Permissions::from_mode(0o700))
            .expect("make the runtime directory private");
        let sandbox = Self { root };
        sandbox.write(
            "project/app.json",
            r#"{"id":"5b1f5c3e-64a5-4ff1-9c8e-0d8a6e4d7b22","name":"Tasks","publisher":"Test",
               "version":"1.0.0.0","platform":"26.0.0.0","application":"26.0.0.0",
               "runtime":"15.0"}"#,
        );
        sandbox.write_configurations(&[
            &cloud("First", Some(tenant)),
            &cloud("Second", Some(tenant)),
        ]);
        sandbox.write(
            "tenants.json",
            &format!(
                r#"{{"tenants":{{"{DEMO}":{{"name":"Demo","kind":"demo"}},
                   "{OTHER}":{{"name":"Other","kind":"demo"}},
                   "{CUSTOMER}":{{"name":"Sample customer","kind":"customer"}}}}}}"#
            ),
        );
        sandbox
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.root.join(path), text).expect("write a sandbox file");
    }

    fn write_configurations(&self, configurations: &[&str]) {
        self.write(
            "project/.vscode/launch.json",
            &format!(
                r#"{{"version":"0.2.0","configurations":[{}]}}"#,
                configurations.join(",")
            ),
        );
    }

    fn environment(&self) -> Vec<(&'static str, String)> {
        let at = |path: &str| self.root.join(path).to_string_lossy().into_owned();
        vec![
            ("HOME", at("home")),
            ("XDG_RUNTIME_DIR", at("run")),
            ("XDG_DATA_HOME", at("data")),
            ("XDG_CACHE_HOME", at("cache")),
            ("AL_LSP_CACHE_DIR", at("cache/al-lsp")),
            ("XDG_CONFIG_HOME", at("config")),
            ("BC_TENANTS_FILE", at("tenants.json")),
            ("BC_ACCESS_TOKEN", FOREIGN_TOKEN.to_string()),
            ("AL_OAUTH_DISABLE_KEYRING", "1".to_string()),
            ("AL_DAEMON_IDLE_SECS", "60".to_string()),
            // Anything that does try to connect finds a closed port.
            ("HTTPS_PROXY", "http://127.0.0.1:9".to_string()),
        ]
    }

    /// Runs `al-explorer` in a terminal and answers each prompt as it appears.
    /// Returns the exit code and what the terminal showed.
    fn in_terminal(
        &self,
        args: &[String],
        extra_env: &[(&str, &str)],
        answers: &[(&str, &str)],
    ) -> (u32, String) {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 50,
                cols: 400,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a terminal");
        let mut command = CommandBuilder::new(al_explorer_binary());
        command.args(args);
        command.cwd(self.root.join("project"));
        for (name, value) in self.environment() {
            command.env(name, value);
        }
        for (name, value) in extra_env {
            command.env(name, value);
        }
        let mut child = pair.slave.spawn_command(command).expect("run al-explorer");
        drop(pair.slave);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().expect("read the terminal");
        let sink = Arc::clone(&shown);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(count @ 1..) = reader.read(&mut chunk) {
                sink.lock().unwrap().extend_from_slice(&chunk[..count]);
            }
        });
        let text = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
        let mut writer = pair.master.take_writer().expect("write to the terminal");
        let deadline = Instant::now() + Duration::from_secs(60);
        for (question, answer) in answers {
            while !text().contains(question) {
                if let Some(status) = child.try_wait().expect("poll al-explorer") {
                    panic!(
                        "al-explorer {args:?} ended with {} before it asked for {question:?}:\n{}",
                        status.exit_code(),
                        text()
                    );
                }
                assert!(Instant::now() < deadline, "no {question:?} in:\n{}", text());
                std::thread::sleep(Duration::from_millis(20));
            }
            writeln!(writer, "{answer}").expect("type an answer");
        }
        loop {
            if let Some(status) = child.try_wait().expect("poll al-explorer") {
                // The reader may still hold the last bytes of a closed terminal.
                std::thread::sleep(Duration::from_millis(200));
                return (status.exit_code(), text());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("al-explorer {args:?} did not end:\n{}", text());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs `al-explorer` with no terminal on any stream.
    fn without_terminal(&self, args: &[String]) -> Output {
        let mut command = Command::new(al_explorer_binary());
        command
            .args(args)
            .current_dir(self.root.join("project"))
            .envs(self.environment())
            .stdin(Stdio::null());
        // A new session has no controlling terminal, so `/dev/tty` is closed to it.
        // SAFETY: `setsid` is async-signal-safe and allocates nothing.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        command.output().expect("run al-explorer")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = Command::new(al_explorer_binary())
            .arg("daemon-shutdown")
            .current_dir(self.root.join("project"))
            .envs(self.environment())
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cloud(name: &str, tenant: Option<&str>) -> String {
    let tenant = tenant.map_or_else(String::new, |tenant| format!(r#","tenant":"{tenant}""#));
    format!(
        r#"{{"name":"{name}","type":"al","request":"launch","environmentType":"Sandbox",
           "environmentName":"{name}","authentication":"AAD"{tenant}}}"#
    )
}

fn task_args(label: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../languages/al/tasks.json");
    let text = std::fs::read_to_string(path).expect("read tasks.json");
    let tasks: serde_json::Value = serde_json::from_str(&text).expect("tasks.json parses");
    tasks
        .as_array()
        .expect("a task array")
        .iter()
        .find(|task| task["label"] == label)
        .unwrap_or_else(|| panic!("no task {label:?}"))["args"]
        .as_array()
        .expect("task arguments")
        .iter()
        .map(|arg| arg.as_str().expect("a string").to_string())
        .collect()
}

const DAEMON_TASKS: [&str; 2] = ["AL: Debug Start", "AL: Download Symbols (Server)"];
const AUTHENTICATE: &str = "AL: Authenticate to Business Central";

fn all_tasks() -> impl Iterator<Item = &'static str> {
    DAEMON_TASKS.into_iter().chain([AUTHENTICATE])
}

/// The tenant guard accepted the answer: the next check, on the token's own
/// tenant, is the one that refuses.
fn assert_passed_the_guard(task: &str, tenant: &str, shown: &str) {
    assert!(
        shown.contains(FOREIGN_TENANT) && !shown.contains("tenant guard refused"),
        "{task} did not get past the tenant guard for {tenant}:\n{shown}"
    );
}

#[test]
fn a_task_asks_for_the_tenant_and_passes_the_guard_with_it() {
    let sandbox = Sandbox::new(DEMO);
    for task in DAEMON_TASKS {
        let (_, shown) = sandbox.in_terminal(&task_args(task), &[], &[(ASKS_TENANT, DEMO)]);
        assert_passed_the_guard(task, DEMO, &shown);
        assert!(
            !shown.contains(ASKS_PURPOSE),
            "{task}: a demo tenant needs no purpose:\n{shown}"
        );
    }
}

#[test]
fn a_task_asks_for_the_purpose_of_a_customer_tenant() {
    let sandbox = Sandbox::new(CUSTOMER);
    for task in DAEMON_TASKS {
        let (_, shown) = sandbox.in_terminal(
            &task_args(task),
            &[],
            &[(ASKS_TENANT, CUSTOMER), (ASKS_PURPOSE, "ticket 1234")],
        );
        assert_passed_the_guard(task, CUSTOMER, &shown);
        assert!(shown.contains("purpose: ticket 1234"), "{task}:\n{shown}");

        let (code, shown) = sandbox.in_terminal(
            &task_args(task),
            &[],
            &[(ASKS_TENANT, CUSTOMER), (ASKS_PURPOSE, "")],
        );
        assert_eq!(code, 3, "{task} with an empty purpose:\n{shown}");
        assert!(shown.contains("is a customer tenant"), "{task}:\n{shown}");
    }
}

/// `--device-code` keeps the sign-in from opening a browser. The rest is the
/// task as shipped, and the proxy sees the request it would send.
#[test]
fn the_authenticate_task_starts_the_sign_in_for_the_typed_tenant() {
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
    let address = format!("http://{}", proxy.local_addr().expect("an address"));
    let (seen, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in proxy.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            if seen.send(line).is_err() {
                break;
            }
        }
    });
    let sandbox = Sandbox::new(DEMO);
    let mut args = task_args(AUTHENTICATE);
    args.push("--device-code".to_string());
    let (code, shown) = sandbox.in_terminal(
        &args,
        &[("HTTPS_PROXY", address.as_str())],
        &[(ASKS_TENANT, DEMO)],
    );
    assert_eq!(code, 1, "the proxy refuses the sign-in:\n{shown}");
    assert!(
        shown.contains(&format!("tenant Demo ({DEMO}) demo")),
        "{shown}"
    );
    let request = requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|error| panic!("no sign-in request ({error}):\n{shown}"));
    assert!(
        request.starts_with("CONNECT login.microsoftonline.com:443"),
        "{request}"
    );
}

/// Every reason to refuse has a text of its own, the same for each task.
#[test]
fn each_refusal_names_its_own_reason() {
    for task in all_tasks() {
        let args = task_args(task);
        let sandbox = Sandbox::new(DEMO);

        let (code, mismatch) = sandbox.in_terminal(&args, &[], &[(ASKS_TENANT, OTHER)]);
        assert_eq!(code, 3, "{task} mismatch:\n{mismatch}");
        assert!(mismatch.contains("does not match"), "{task}:\n{mismatch}");

        let output = sandbox.without_terminal(&args);
        let missing = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(
            output.status.code(),
            Some(3),
            "{task} no answer:\n{missing}"
        );
        assert!(
            missing.contains("pass --tenant <GUID>"),
            "{task}:\n{missing}"
        );
        assert!(
            !missing.contains("has no `tenant`"),
            "{task} blames the launch configuration, which names its tenant:\n{missing}"
        );

        sandbox.write("project/.vscode/launch.json", r#"{"configurations":[]}"#);
        let (code, configuration) = sandbox.in_terminal(&args, &[], &[]);
        assert_ne!(code, 0, "{task}:\n{configuration}");
        assert!(
            configuration.contains("al-explorer init-debug")
                && !configuration.contains("has no `tenant`"),
            "{task} does not say that there is no launch configuration:\n{configuration}"
        );

        sandbox.write_configurations(&[&cloud("First", None)]);
        let (code, field) = sandbox.in_terminal(&args, &[], &[(ASKS_TENANT, DEMO)]);
        assert_ne!(code, 0, "{task}:\n{field}");
        assert!(field.contains("has no `tenant`"), "{task}:\n{field}");

        sandbox.write_configurations(&[&cloud("First", Some(DEMO))]);
        std::fs::remove_file(sandbox.root.join("tenants.json")).expect("remove the registry");
        let (code, registry) = sandbox.in_terminal(&args, &[], &[(ASKS_TENANT, DEMO)]);
        assert_eq!(code, 3, "{task}:\n{registry}");
        assert!(registry.contains("tenants.json"), "{task}:\n{registry}");
        assert!(!registry.contains("does not match"), "{task}:\n{registry}");
    }
}

/// Sign-out through the CLI, the daemon and MCP with a tenant that is empty,
/// of the wrong type or listed nowhere. Two made up sign-ins are cached and
/// stay until a clear with no tenant, which signs out of both.
#[test]
fn a_malformed_tenant_signs_out_of_nothing() {
    let sandbox = Sandbox::new(DEMO);
    sandbox.write_configurations(&[&cloud("First", Some(DEMO)), &cloud("Second", Some(OTHER))]);
    let oauth = sandbox.root.join("cache/al-lsp/oauth");
    std::fs::create_dir_all(&oauth).unwrap();
    let files = [DEMO, OTHER].map(|tenant| oauth.join(format!("{tenant}.json")));
    for file in &files {
        std::fs::write(file, "{}").unwrap();
    }
    let both_kept = |after: &str| {
        for file in &files {
            assert!(file.exists(), "{after} removed {}", file.display());
        }
    };
    let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();

    for cmd in ["clear", "status"] {
        let output =
            sandbox.without_terminal(&args(&["authenticate", cmd, "--tenant", "", "--json"]));
        assert!(!output.status.success(), "{cmd} --tenant \"\" succeeded");
        both_kept(cmd);
    }
    let output = sandbox.without_terminal(&args(&[
        "authenticate",
        "clear",
        "--tenant",
        FOREIGN_TENANT,
        "--json",
    ]));
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains(r#""cleared": 0"#), "{shown}");
    both_kept("a tenant the project does not list");

    let mut mcp = Command::new(al_test_harness::al_lsp_binary())
        .args(["mcp", "--project"])
        .arg(sandbox.root.join("project"))
        .current_dir(sandbox.root.join("project"))
        .envs(sandbox.environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start al-lsp mcp");
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut ask = |id: Option<u64>, message: serde_json::Value| {
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        let id = id?;
        loop {
            let line = lines.next().expect("an MCP answer").unwrap();
            let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == id {
                return Some(answer);
            }
        }
    };
    ask(
        Some(1),
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                       "clientInfo": {"name": "harness", "version": "0"}}}),
    );
    ask(
        None,
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    for (id, params) in [
        (2, serde_json::json!({"cmd": "clear", "tenant": ""})),
        (3, serde_json::json!({"cmd": "clear", "tenant": 7})),
        (4, serde_json::json!({"cmd": "clear", "tenant": null})),
        (5, serde_json::json!({"cmd": "logout", "tenant": DEMO})),
        (6, serde_json::json!({"cmd": "status", "tenant": "  "})),
    ] {
        let answer = ask(
            Some(id),
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "al_call",
                           "arguments": {"method": "authenticate", "params": params}}}),
        )
        .unwrap();
        assert_eq!(answer["result"]["isError"], true, "{params}: {answer}");
        both_kept(&params.to_string());
    }
    let _ = mcp.kill();
    let _ = mcp.wait();

    let output = sandbox.without_terminal(&args(&["authenticate", "clear", "--json"]));
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains(r#""cleared": 2"#), "{shown}");
    for file in &files {
        assert!(!file.exists(), "{}", file.display());
    }
}

/// The daemon has no terminal after startup. Ask the caller to sign in
/// separately instead of sending a device code to the closed stderr pipe.
#[test]
fn a_detached_download_returns_the_sign_in_command() {
    let sandbox = Sandbox::new(DEMO);
    let output = Command::new(al_explorer_binary())
        .args([
            "download-symbols",
            "--source",
            "server",
            "--tenant",
            DEMO,
            "--json",
        ])
        .current_dir(sandbox.root.join("project"))
        .envs(sandbox.environment())
        .env_remove("BC_ACCESS_TOKEN")
        .env_remove("BC_TOKEN")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .output()
        .expect("run the download");
    assert_eq!(output.status.code(), Some(1));
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = reply["results"].as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        assert!(
            row["error"]
                .as_str()
                .unwrap()
                .contains("al-explorer authenticate login --ask-tenant"),
            "{row}"
        );
    }
    // dirs::data_local_dir uses the sandbox home on macOS and XDG_DATA_HOME on Linux.
    let data = if cfg!(target_os = "macos") {
        sandbox.root.join("home/Library/Application Support")
    } else {
        sandbox.root.join("data")
    };
    let log = std::fs::read_to_string(data.join("al-lsp/logs/al-lsp.log")).unwrap();
    assert!(!log.contains("a sign-in message was sent"), "{log}");
}

/// An on-premises server has no Entra tenant, so there is nothing to ask.
#[test]
fn an_on_premises_project_is_not_asked() {
    let sandbox = Sandbox::new(DEMO);
    sandbox.write_configurations(&[r#"{"name":"Local","type":"al","request":"launch",
        "environmentType":"OnPrem","server":"http://127.0.0.1:9","serverInstance":"BC",
        "authentication":"UserPassword"}"#]);
    for task in DAEMON_TASKS {
        let (_, shown) = sandbox.in_terminal(&task_args(task), &[], &[]);
        assert!(!shown.contains(ASKS_TENANT), "{task}:\n{shown}");
    }
}

/// The tasks name no tenant, purpose or token.
#[test]
fn no_shipped_task_holds_a_tenant_or_a_token() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../languages/al/tasks.json");
    let text = std::fs::read_to_string(path)
        .expect("read tasks.json")
        .to_ascii_lowercase();
    for word in ["--tenant", "--purpose", "token\"", "bc_"] {
        assert!(!text.contains(word), "tasks.json holds {word}");
    }
}
