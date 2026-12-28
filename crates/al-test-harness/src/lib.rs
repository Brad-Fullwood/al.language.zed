//! End-to-end test client for the AL language server.
//!
//! Spawns the `al-lsp` binary over stdio and speaks the LSP protocol,
//! providing a high-level API for end-to-end testing of every capability.
//!
//! # Transport
//!
//! Stdio only — `LspClient::spawn` launches al-lsp as a child process. The
//! daemon mode speaks a different line-delimited JSON-RPC protocol via
//! [`al_protocol::DaemonClient`], so the two transports cannot share a
//! single client. Tests that need to exercise the daemon should drive
//! `DaemonClient` directly.
//!
//! # This crate does not build what it runs
//!
//! Nothing in this manifest depends on `al-lsp` or `al-explorer`, so cargo
//! will not rebuild them for a plain `cargo test -p al-test-harness`: the
//! suite measures whichever binaries are sitting in `target/`. Build the
//! workspace first, as the `Makefile` targets do. `find_binary` refuses a
//! binary older than the crate sources rather than reporting a result for the
//! previous build.
//!
//! # Usage
//! ```no_run
//! use al_test_harness::LspClient;
//!
//! #[tokio::test]
//! async fn test_hover() {
//!     let mut client = LspClient::spawn("path/to/project").await.unwrap();
//!     client.open_file("src/test.al", "codeunit 50100 Test { }").await;
//!     let hover = client.hover("src/test.al", 0, 0).await;
//!     assert!(hover.is_some());
//!     client.shutdown().await;
//! }
//! ```

mod daemon_reaper;
mod edits;
mod protocol;
mod test_env;

pub use daemon_reaper::{reap_tracked_daemons, track_project_daemon};
pub use test_env::isolate as isolate_test_environment;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

/// The connected work order objects used in editor and compiler tests.
pub const WORK_ORDER_FILES: [&str; 8] = [
    "src/WorkOrderStaging.Table.al",
    "src/WorkOrderStatus.Enum.al",
    "src/WorkOrderAction.Enum.al",
    "src/WorkOrderHelper.Codeunit.al",
    "src/WorkOrderPostTask.Codeunit.al",
    "src/WorkOrderProcessStaging.Report.al",
    "src/WorkOrderStagingList.Page.al",
    "src/WorkOrderTest.PermissionSet.al",
];

/// Return the path to the bundled test AL project.
///
/// Used in every e2e test file — centralised here to avoid copy-paste drift.
///
/// The two directories are joined separately because `join` does not rewrite
/// separators: `join("data/test_al_project")` kept the forward slash on
/// Windows, and a test comparing this path against one the daemon reported
/// (all backslashes, because the daemon canonicalises its root) never matched.
///
/// Asking for the fixture registers its daemon for cleanup: a test that uses
/// the fixture is the reason a daemon for it exists, and that daemon used to
/// outlive the whole run.
pub fn test_project_dir() -> PathBuf {
    test_env::isolate();
    let project = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join("test_al_project");
    track_project_daemon(&project);
    project
}

use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, Mutex};

pub use edits::apply_edits;
pub use protocol::*;

/// Crates no spawned binary links, so editing them cannot make one stale:
/// this harness itself, and the Zed extension, which builds to wasm.
const NOT_LINKED_BY_ANY_BINARY: [&str; 2] = ["al-test-harness", "zed-al"];

/// The workspace crates the binary built from `crate_name` links: the crate
/// itself plus every crate reached through `path = "../<crate>"` entries in a
/// `[dependencies]` or `[target.*.dependencies]` section, transitively.
/// Dev-dependencies never reach a binary. `None` when `crate_name` is not a
/// workspace crate.
///
/// Without this, editing al-explorer marked al-lsp stale even though cargo
/// rightly left al-lsp alone, and every harness test refused to run until
/// something relinked al-lsp.
fn linked_crates(
    workspace_root: &Path,
    crate_name: &str,
) -> Option<std::collections::HashSet<String>> {
    let crates = workspace_root.join("crates");
    if !crates.join(crate_name).join("Cargo.toml").is_file() {
        return None;
    }
    let mut linked = std::collections::HashSet::new();
    let mut pending = vec![crate_name.to_string()];
    while let Some(name) = pending.pop() {
        if !linked.insert(name.clone()) {
            continue;
        }
        let Ok(manifest) = std::fs::read_to_string(crates.join(&name).join("Cargo.toml")) else {
            continue;
        };
        let mut in_dependencies = false;
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('[') {
                in_dependencies = line == "[dependencies]"
                    || (line.starts_with("[target.") && line.ends_with(".dependencies]"));
                continue;
            }
            if !in_dependencies {
                continue;
            }
            if let Some(rest) = line.split("path = \"../").nth(1) {
                if let Some(dependency) = rest.split('"').next() {
                    pending.push(dependency.to_string());
                }
            }
        }
    }
    Some(linked)
}

/// Newest modification time under the `src/` or `Cargo.toml` of a crate the
/// spawned binary links: the crates in `linked` when known, otherwise any
/// crate a spawned binary could link.
fn newest_source_mtime(
    workspace_root: &Path,
    linked: Option<&std::collections::HashSet<String>>,
) -> Option<std::time::SystemTime> {
    fn walk(dir: &Path, newest: &mut Option<std::time::SystemTime>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                walk(&path, newest);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                if let Ok(modified) = metadata.modified() {
                    if newest.is_none_or(|current| modified > current) {
                        *newest = Some(modified);
                    }
                }
            }
        }
    }

    let mut newest = None;
    let crates = workspace_root.join("crates");
    let Ok(entries) = std::fs::read_dir(&crates) else {
        return None;
    };
    for entry in entries.flatten() {
        let skip = entry.file_name().to_str().is_some_and(|name| match linked {
            Some(linked) => !linked.contains(name),
            None => NOT_LINKED_BY_ANY_BINARY.contains(&name),
        });
        if skip {
            continue;
        }
        let src = entry.path().join("src");
        if src.is_dir() {
            walk(&src, &mut newest);
        }
        if let Ok(metadata) = std::fs::metadata(entry.path().join("Cargo.toml")) {
            if let Ok(modified) = metadata.modified() {
                if newest.is_none_or(|current| modified > current) {
                    newest = Some(modified);
                }
            }
        }
    }
    newest
}

/// Refuse a binary older than the crate sources.
///
/// The harness spawns whatever is in `target/`, and nothing makes cargo
/// rebuild it for a `cargo test -p al-test-harness`, so a stale binary would
/// silently make the suite describe the previous build. Set
/// `AL_HARNESS_ALLOW_STALE_BINARY=1` to run against a binary on purpose.
fn assert_binary_is_current(binary: &Path, workspace_root: &Path) {
    if std::env::var_os("AL_HARNESS_ALLOW_STALE_BINARY").is_some() {
        return;
    }
    // Binaries are named after the crate that builds them (al-lsp, al-explorer).
    let linked = binary
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|crate_name| linked_crates(workspace_root, crate_name));
    let (Ok(metadata), Some(newest_source)) = (
        std::fs::metadata(binary),
        newest_source_mtime(workspace_root, linked.as_ref()),
    ) else {
        return;
    };
    let Ok(built) = metadata.modified() else {
        return;
    };
    assert!(
        built >= newest_source,
        "{} is older than the crate sources, so this run would describe the \
         previous build. Run `cargo build --workspace` first, or set \
         AL_HARNESS_ALLOW_STALE_BINARY=1 to use it anyway.",
        binary.display()
    );
}

/// Build output directories to search, `(target dir, profile)`. A set
/// `CARGO_TARGET_DIR` comes first, so a run with a redirected target dir uses
/// the binaries it just built instead of falling back to an installed copy on
/// `PATH`. The workspace `target` follows.
fn target_dirs(workspace_root: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        roots.push(PathBuf::from(dir));
    }
    roots.push(workspace_root.join("target"));
    roots
        .into_iter()
        .flat_map(|root| [(root.clone(), "debug"), (root, "release")])
        .collect()
}

/// Locate a workspace executable. Explicit pins let paired editor and CLI
/// comparisons use a saved build even while Cargo produces another one.
pub fn workspace_binary(name: &str) -> PathBuf {
    test_env::isolate();
    resolve_workspace_binary(name, |key| std::env::var_os(key))
}

fn resolve_workspace_binary(
    name: &str,
    env: impl FnOnce(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    let pin = match name {
        "al-lsp" => Some("AL_LSP_BIN"),
        "al-explorer" => Some("AL_EXPLORER_BIN"),
        _ => None,
    };
    if let Some(path) = pin.and_then(env) {
        return PathBuf::from(path);
    }

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let binary_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    for (target, profile) in target_dirs(&workspace_root) {
        let candidate = target.join(profile).join(&binary_name);
        if candidate.exists() {
            assert_binary_is_current(&candidate, &workspace_root);
            return candidate;
        }
    }
    PathBuf::from(binary_name)
}

/// Path to the built `al-lsp` binary (honors the `AL_LSP_BIN` override used by
/// coverage runs).
pub fn al_lsp_binary() -> PathBuf {
    workspace_binary("al-lsp")
}

/// Path to the CLI/TUI. AL_EXPLORER_BIN pins the executable whose sibling
/// al-lsp will serve CLI requests.
pub fn al_explorer_binary() -> PathBuf {
    workspace_binary("al-explorer")
}

/// Stop any daemon already serving `project_dir`, so the next CLI call starts a
/// fresh one from the selected CLI build.
///
/// The daemon is a per-project singleton that outlives the test that started
/// it. Without this, a test whose result depends on how `al-lsp` was *built* —
/// for example the `semantic` feature — silently measures whichever binary an
/// earlier run happened to leave resident, so the same command passes or fails
/// depending on working-tree history. Returns whether the shutdown command
/// succeeded; "no daemon was running" is a success.
///
/// The project is also registered for cleanup, so the daemon this call clears
/// the way for is stopped when the test binary ends.
pub fn stop_project_daemon(project_dir: &Path) -> bool {
    track_project_daemon(project_dir);
    std::process::Command::new(al_explorer_binary())
        .arg("daemon-shutdown")
        .current_dir(project_dir)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn lsp_range(range: std::ops::Range<(u32, u32)>) -> Value {
    let position =
        |(line, character): (u32, u32)| serde_json::json!({ "line": line, "character": character });
    serde_json::json!({ "start": position(range.start), "end": position(range.end) })
}

fn response_array(method: &str, result: Value) -> Vec<Value> {
    if result.is_null() {
        return Vec::new();
    }
    result
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("{method} returned an invalid response: {result}"))
}

pub struct LspClient {
    /// `None` after `shutdown` drops it to signal EOF to the server.
    writer: Option<tokio::process::ChildStdin>,
    /// The language server this client speaks to. Transport is stdio only,
    /// so there is exactly one kind of child to wait on.
    child: Child,
    next_id: AtomicI64,
    pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>>,
    notifications: mpsc::Receiver<(String, Value)>,
    /// Notifications consumed by internal waits that should still be visible to tests.
    buffered_notifications: VecDeque<(String, Value)>,
    root_path: PathBuf,
    open_docs: HashMap<String, i32>, // uri -> version
    /// The button pressed on a message that offers it, see [`press`](Self::press).
    button: Option<String>,
    /// The server's `initialize` response, kept for capability checks.
    initialize_result: Value,
}

impl LspClient {
    /// Spawn al-lsp as a child process and perform the initialize handshake.
    ///
    /// This is the standard entry point for tests and Zed integration.
    pub async fn spawn(project_root: impl AsRef<Path>) -> Result<Self, Box<dyn std::error::Error>> {
        Self::spawn_with_snippets(project_root, false).await
    }

    /// Like [`spawn`](Self::spawn), with the client's `snippetSupport`
    /// completion capability set. Zed advertises it, so the journey test needs it.
    pub async fn spawn_with_snippets(
        project_root: impl AsRef<Path>,
        snippet_support: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::spawn_with_env(project_root, snippet_support, &[]).await
    }

    /// Like [`spawn_with_snippets`](Self::spawn_with_snippets), with variables
    /// set on top of this process's environment.
    pub async fn spawn_with_env(
        project_root: impl AsRef<Path>,
        snippet_support: bool,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut client = Self::spawn_without_index_wait(project_root, snippet_support, env).await?;
        client.wait_for_workspace().await?;
        Ok(client)
    }

    /// Return immediately after sending `initialized`, so the client can
    /// send didOpen and type while the project index is being built.
    pub async fn spawn_without_index_wait(
        project_root: impl AsRef<Path>,
        snippet_support: bool,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let capabilities = serde_json::json!({
            "window": {
                "workDoneProgress": true,
                "showMessage": { "messageActionItem": { "additionalPropertiesSupport": true } },
                "showDocument": { "support": true }
            },
            "textDocument": {
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "completion": { "completionItem": { "snippetSupport": snippet_support } },
                "definition": {},
                "references": {},
                "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                "formatting": {},
                "semanticTokens": {
                    "requests": { "full": true },
                    "tokenTypes": [
                        "keyword", "type", "string", "number", "comment",
                        "operator", "property", "variable", "function",
                        "parameter", "enumMember", "namespace"
                    ],
                    "tokenModifiers": [],
                    "formats": ["relative"]
                },
                "rename": { "prepareSupport": true },
                "codeAction": {},
                "signatureHelp": {},
                "inlayHint": {},
                "foldingRange": {}
            },
            "workspace": {
                "workspaceFolders": true,
                "symbol": {}
            }
        });
        Self::spawn_with_capabilities(project_root, capabilities, env, Value::Null).await
    }

    /// Replay the capabilities from an isolated Zed 1.33 initialize
    /// request. As in the editor, a file can open immediately, before
    /// workspace indexing finishes. The fixture contains no project paths.
    pub async fn spawn_zed(
        project_root: impl AsRef<Path>,
        options: Value,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::spawn_zed_with_env(project_root, options, &[]).await
    }

    /// Override just the child environment, for example to simulate the
    /// first editor launch after installing a compiler in a custom location.
    pub async fn spawn_zed_with_env(
        project_root: impl AsRef<Path>,
        options: Value,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let capabilities =
            serde_json::from_str(include_str!("../data/zed-1.33-capabilities.json"))?;
        Self::spawn_with_capabilities(project_root, capabilities, env, options).await
    }

    async fn spawn_with_capabilities(
        project_root: impl AsRef<Path>,
        capabilities: Value,
        env: &[(&str, &std::ffi::OsStr)],
        options: Value,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let binary = al_lsp_binary();
        let root_path = std::path::absolute(project_root.as_ref())?;

        tracing::info!(binary = %binary.display(), root = %root_path.display(), "spawning al-lsp");

        let mut cmd = tokio::process::Command::new(&binary);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .current_dir(&root_path)
            .envs(env.iter().copied());
        // Only force RUST_LOG=debug if the test author hasn't already set it.
        // Allows quiet CI runs via `RUST_LOG=warn cargo test -p al-test-harness`.
        if std::env::var_os("RUST_LOG").is_none() {
            cmd.env("RUST_LOG", "debug");
        }
        let mut child = cmd.spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or("al-lsp child stdin not available")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("al-lsp child stdout not available")?;

        let mut client = Self::from_transport(stdin, BufReader::new(stdout), child, root_path);

        client.initialize_result = client.initialize(capabilities, options).await?;
        Ok(client)
    }

    /// Construct an LspClient from the child's stdio halves.
    ///
    /// The reader is consumed by a background task; the writer is stored for
    /// sending requests and notifications.
    fn from_transport(
        writer: tokio::process::ChildStdin,
        reader: BufReader<tokio::process::ChildStdout>,
        child: Child,
        root_path: PathBuf,
    ) -> Self {
        let pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // Bound notification buffering so a misbehaving server flooding
        // $/progress or window/logMessage cannot grow memory unbounded. 10k is
        // huge for a test session — well above the largest legitimate burst
        // we've seen. On overflow `read_loop` logs+drops the notification
        // rather than backpressuring (which would stall the reader and break
        // request/response routing).
        let (notif_tx, notif_rx) = mpsc::channel(10_000);

        let pending_clone = pending.clone();
        tokio::spawn(async move {
            read_loop(reader, pending_clone, notif_tx).await;
        });

        LspClient {
            writer: Some(writer),
            child,
            next_id: AtomicI64::new(1),
            pending,
            notifications: notif_rx,
            buffered_notifications: VecDeque::new(),
            root_path,
            open_docs: HashMap::new(),
            button: None,
            initialize_result: Value::Null,
        }
    }

    async fn initialize(
        &mut self,
        capabilities: Value,
        options: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let root_uri = self.file_uri("");
        let mut params = serde_json::json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": capabilities,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": self.root_path.file_name().and_then(|n| n.to_str()).unwrap_or("project")
            }]
        });

        if !options.is_null() {
            params["initializationOptions"] = options;
        }
        let result = self.request("initialize", params).await?;

        // Send initialized notification — triggers async workspace init
        self.notify("initialized", serde_json::json!({})).await?;

        Ok(result)
    }

    /// al-lsp gates workspace/symbol on a complete generation. The first
    /// successful response is enough, including null in a new project.
    /// A narrow query avoids returning the whole symbol list to every test.
    async fn wait_for_workspace(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let seconds = std::env::var("AL_TEST_INIT_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60);
        let probe = self
            .begin_request(
                "workspace/symbol",
                serde_json::json!({ "query": "__AL_TEST_WORKSPACE_READY__" }),
            )
            .await?;
        let result = self
            .await_response(
                probe,
                tokio::time::Duration::from_secs(seconds),
                "AL_TEST_INIT_TIMEOUT",
            )
            .await?;
        if !result.is_null() && !result.is_array() {
            return Err(format!("Invalid workspace/symbol response: {result}").into());
        }
        Ok(())
    }

    /// Open a file in the server and wait until the server has processed it.
    ///
    /// Waits for `textDocument/publishDiagnostics` for the opened URI, which
    /// signals that parsing + linting are complete. Falls back to a 5-second
    /// timeout (configurable via `AL_TEST_DIAG_TIMEOUT_MS`) so tests don't
    /// hang if the server never publishes. A missing acknowledgement fails the
    /// caller: allowing the test to continue would make every later assertion
    /// capable of observing the pre-open workspace snapshot and passing
    /// without exercising the requested document.
    pub async fn open_file(&mut self, relative_path: &str, content: &str) {
        let uri = self.file_uri(relative_path);
        assert!(
            self.open_file_within(relative_path, content, diag_wait_timeout())
                .await
                .is_some(),
            "server did not acknowledge textDocument/didOpen for {uri} version 1"
        );
    }

    /// Like [`open_file`](Self::open_file) with an explicit wait limit and no
    /// panic: returns how long the server took to acknowledge the open, or
    /// `None` when it never did within `timeout`. The journey probe uses it to
    /// measure the first open, which waits for the project scan and the
    /// semantic bridge start.
    pub async fn open_file_within(
        &mut self,
        relative_path: &str,
        content: &str,
        timeout: tokio::time::Duration,
    ) -> Option<tokio::time::Duration> {
        let uri = self.file_uri(relative_path);
        let started = tokio::time::Instant::now();
        let version = self.send_open(&uri, content, 1).await;
        if self.wait_for_diagnostics(&uri, version, timeout).await {
            Some(started.elapsed())
        } else {
            None
        }
    }

    /// Send didOpen at version zero, as Zed does even on reopen, without
    /// blocking the next keystroke on diagnostics.
    pub async fn open_file_no_wait(&mut self, relative_path: &str, content: &str) -> i32 {
        let uri = self.file_uri(relative_path);
        self.send_open(&uri, content, 0).await
    }

    async fn send_open(&mut self, uri: &str, content: &str, version: i32) -> i32 {
        self.open_docs.insert(uri.to_owned(), version);

        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": "al",
                "version": version,
                "text": content
            }
        });

        self.notify("textDocument/didOpen", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didOpen notify failed for {uri}: {error}")
            });
        version
    }

    /// Replace an open buffer, then wait for diagnostics at its next version.
    ///
    /// For Zed's incremental keystrokes use [`Self::change_range_no_wait`].
    pub async fn change_file(&mut self, relative_path: &str, new_content: &str) {
        let uri = self.file_uri(relative_path);
        let version = self
            .send_change(&uri, serde_json::json!({ "text": new_content }))
            .await;
        assert!(
            self.wait_for_diagnostics(&uri, version, diag_wait_timeout())
                .await,
            "server did not acknowledge textDocument/didChange for {uri} version {version}"
        );
    }

    /// Wait for `textDocument/publishDiagnostics` for `uri` and `version`, up to
    /// `timeout`.
    ///
    /// Returns `true` if the diagnostic arrived, `false` on timeout or transport
    /// failure. Requests are answered before buffering so tests can
    /// still inspect them via `drain_notifications`. Callers treat `false` as
    /// an assertion failure; it is never a successful test acknowledgement.
    async fn wait_for_diagnostics(
        &mut self,
        uri: &str,
        version: i32,
        timeout: tokio::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.notifications.recv()).await {
                Ok(Some((method, params))) => {
                    let is_our_diag = method == "textDocument/publishDiagnostics"
                        && params.get("uri").and_then(|v| v.as_str()) == Some(uri)
                        && params.get("version").and_then(|v| v.as_i64()) == Some(version.into());
                    if let Err(error) = self.receive(method, params).await {
                        tracing::error!(uri, %error, "wait_for_diagnostics: failed to answer server request");
                        return false;
                    }
                    if is_our_diag {
                        return true;
                    }
                }
                Ok(None) => {
                    tracing::error!(uri, "wait_for_diagnostics: notification channel closed before publishDiagnostics");
                    return false;
                }
                Err(_) => {
                    tracing::error!(
                        uri,
                        timeout_ms = timeout.as_millis(),
                        "wait_for_diagnostics: timed out — server did not publish diagnostics in time (set AL_TEST_DIAG_TIMEOUT_MS to extend)"
                    );
                    return false;
                }
            }
        }
    }

    /// Send a text change WITHOUT waiting for diagnostics (simulates rapid typing).
    ///
    /// Use this for testing rapid-fire edits where you don't want to wait
    /// for the server to process each one.
    pub async fn change_file_no_wait(&mut self, relative_path: &str, new_content: &str) {
        let uri = self.file_uri(relative_path);
        self.send_change(&uri, serde_json::json!({ "text": new_content }))
            .await;
    }

    /// Send one incremental change in zero-based (line, UTF-16 column)
    /// coordinates. Subsequent keys and requests can follow immediately.
    pub async fn change_range_no_wait(
        &mut self,
        relative_path: &str,
        range: std::ops::Range<(u32, u32)>,
        text: &str,
    ) -> i32 {
        let uri = self.file_uri(relative_path);
        assert!(
            self.open_docs.contains_key(&uri),
            "edit of an unopened document: {uri}"
        );
        self.send_change(
            &uri,
            serde_json::json!({
                "range": lsp_range(range),
                "text": text,
            }),
        )
        .await
    }

    async fn send_change(&mut self, uri: &str, change: Value) -> i32 {
        let version = self.open_docs.get(uri).copied().unwrap_or(1) + 1;
        self.open_docs.insert(uri.to_owned(), version);
        let params = serde_json::json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [change]
        });
        self.notify("textDocument/didChange", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didChange notify failed for {uri}: {error}")
            });
        version
    }

    /// Notify the server after the test has written the file to its temporary
    /// workspace. Zed reports the watcher event before didSave, without text.
    pub async fn notify_saved(&mut self, relative_path: &str) {
        let uri = self.file_uri(relative_path);
        assert!(
            self.open_docs.contains_key(&uri),
            "saving closed file {uri}"
        );
        self.files_changed_on_disk(&[(relative_path, 2)]).await;
        self.notify(
            "textDocument/didSave",
            serde_json::json!({ "textDocument": { "uri": uri } }),
        )
        .await
        .unwrap_or_else(|error| panic!("textDocument/didSave notify failed for {uri}: {error}"));
    }

    pub async fn close_file(&mut self, relative_path: &str) {
        let uri = self.file_uri(relative_path);
        self.open_docs.remove(&uri);

        let params = serde_json::json!({
            "textDocument": { "uri": uri }
        });

        self.notify("textDocument/didClose", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didClose notify failed for {uri}: {error}")
            });
    }

    pub async fn change_configuration(&mut self, settings: Value) {
        let params = serde_json::json!({
            "settings": settings
        });

        self.notify("workspace/didChangeConfiguration", params)
            .await
            .unwrap_or_else(|error| {
                panic!("workspace/didChangeConfiguration notify failed: {error}")
            });
    }

    pub async fn prepare_rename(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = self
            .request("textDocument/prepareRename", params)
            .await
            .expect("prepareRename request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    pub async fn hover(&mut self, relative_path: &str, line: u32, character: u32) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = self
            .request("textDocument/hover", params)
            .await
            .expect("hover request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    pub async fn completion(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Vec<Value> {
        self.completion_with_context(
            relative_path,
            line,
            character,
            serde_json::json!({"triggerKind": 1}),
        )
        .await
    }

    /// Type a trigger character, as distinct from invoking the menu manually.
    pub async fn triggered_completion(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
        trigger: char,
    ) -> Vec<Value> {
        self.completion_with_context(
            relative_path,
            line,
            character,
            serde_json::json!({"triggerKind": 2, "triggerCharacter": trigger}),
        )
        .await
    }

    async fn completion_with_context(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
        context: Value,
    ) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": context
        });

        let result = self
            .request("textDocument/completion", params)
            .await
            .expect("completion request failed");
        if let Some(items) = result.get("items").and_then(Value::as_array) {
            items.clone()
        } else if let Some(items) = result.as_array() {
            items.clone()
        } else if result.is_null() {
            Vec::new()
        } else {
            panic!("invalid completion response: {result}");
        }
    }

    pub async fn definition(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = self
            .request("textDocument/definition", params)
            .await
            .expect("definition request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    pub async fn references(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": { "includeDeclaration": true }
        });

        let result = self
            .request("textDocument/references", params)
            .await
            .expect("references request failed");
        response_array("textDocument/references", result)
    }

    pub async fn document_symbols(&mut self, relative_path: &str) -> Vec<Value> {
        self.try_document_symbols(relative_path)
            .await
            .expect("documentSymbol request failed")
    }

    /// Fallible document-symbol request for protocol tests that intentionally
    /// exercise cancellation or error responses.
    pub async fn try_document_symbols(
        &mut self,
        relative_path: &str,
    ) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({ "textDocument": { "uri": uri } });

        let result = self.request("textDocument/documentSymbol", params).await?;
        Ok(response_array("textDocument/documentSymbol", result))
    }

    pub async fn semantic_tokens(&mut self, relative_path: &str) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({ "textDocument": { "uri": uri } });

        let result = self
            .request("textDocument/semanticTokens/full", params)
            .await
            .expect("semanticTokens request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    pub async fn folding_ranges(&mut self, relative_path: &str) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({ "textDocument": { "uri": uri } });

        let result = self
            .request("textDocument/foldingRange", params)
            .await
            .expect("foldingRange request failed");
        response_array("textDocument/foldingRange", result)
    }

    pub async fn format(&mut self, relative_path: &str) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "options": { "tabSize": 4, "insertSpaces": true }
        });

        let result = self
            .request("textDocument/formatting", params)
            .await
            .expect("formatting request failed");
        response_array("textDocument/formatting", result)
    }

    pub async fn signature_help(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = self
            .request("textDocument/signatureHelp", params)
            .await
            .expect("signatureHelp request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    pub async fn code_lens(&mut self, relative_path: &str) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
        });

        let result = self
            .request("textDocument/codeLens", params)
            .await
            .expect("codeLens request failed");
        response_array("textDocument/codeLens", result)
    }

    pub async fn code_actions(
        &mut self,
        relative_path: &str,
        start_line: u32,
        end_line: u32,
    ) -> Vec<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": start_line, "character": 0 },
                "end": { "line": end_line, "character": 0 }
            },
            "context": { "diagnostics": [] }
        });

        let result = self
            .request("textDocument/codeAction", params)
            .await
            .expect("codeAction request failed");
        response_array("textDocument/codeAction", result)
    }

    pub async fn inlay_hints(
        &mut self,
        relative_path: &str,
        start_line: u32,
        end_line: u32,
    ) -> Vec<Value> {
        self.inlay_hints_in_range(relative_path, (start_line, 0)..(end_line, 0))
            .await
    }

    /// Request just the visible span, including partial lines and split calls.
    pub async fn inlay_hints_in_range(
        &mut self,
        relative_path: &str,
        range: std::ops::Range<(u32, u32)>,
    ) -> Vec<Value> {
        let params = serde_json::json!({
            "textDocument": { "uri": self.file_uri(relative_path) },
            "range": lsp_range(range),
        });
        let result = self
            .request("textDocument/inlayHint", params)
            .await
            .expect("inlayHint request failed");
        response_array("textDocument/inlayHint", result)
    }

    pub async fn rename(
        &mut self,
        relative_path: &str,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> Option<Value> {
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "newName": new_name
        });

        let result = self
            .request("textDocument/rename", params)
            .await
            .expect("rename request failed");
        if result.is_null() {
            None
        } else {
            Some(result)
        }
    }

    /// Send `workspace/didChangeWatchedFiles` for paths relative to the
    /// project, each with its LSP change type (1 created, 2 changed, 3 deleted).
    pub async fn files_changed_on_disk(&mut self, changes: &[(&str, u32)]) {
        let changes: Vec<Value> = changes
            .iter()
            .map(|(relative_path, change_type)| {
                serde_json::json!({ "uri": self.file_uri(relative_path), "type": change_type })
            })
            .collect();
        self.notify(
            "workspace/didChangeWatchedFiles",
            serde_json::json!({ "changes": changes }),
        )
        .await
        .expect("workspace/didChangeWatchedFiles notify failed");
    }

    pub async fn workspace_symbol(&mut self, query: &str) -> Vec<Value> {
        let params = serde_json::json!({ "query": query });

        let result = self
            .request("workspace/symbol", params)
            .await
            .expect("workspace/symbol request failed");
        response_array("workspace/symbol", result)
    }

    /// Wait for a server event without issuing another command. Answer server
    /// requests as they arrive and expose their parameters for assertions.
    pub async fn next_notification(
        &mut self,
        timeout: tokio::time::Duration,
    ) -> Option<(String, Value)> {
        if let Some(message) = self.buffered_notifications.pop_front() {
            return Some(message);
        }
        let (method, params) = tokio::time::timeout(timeout, self.notifications.recv())
            .await
            .ok()?
            .expect("server closed while waiting for an event");
        self.receive(method, params)
            .await
            .expect("answer server request");
        self.buffered_notifications.pop_front()
    }

    /// Includes notifications buffered by internal waits (e.g. `open_file`).
    pub fn drain_notifications(&mut self) -> Vec<(String, Value)> {
        let mut result: Vec<_> = self.buffered_notifications.drain(..).collect();
        while let Ok(notif) = self.notifications.try_recv() {
            result.push(notif);
        }
        result
    }

    /// The latest `publishDiagnostics` payload per URI.
    ///
    /// Earlier publishes for the same URI in the same batch are dropped. Use
    /// [`drain_diagnostic_publishes`](Self::drain_diagnostic_publishes) when the
    /// order and the count of publishes are what the test is about.
    pub fn drain_diagnostics(&mut self) -> HashMap<String, Vec<Value>> {
        let mut result: HashMap<String, Vec<Value>> = HashMap::new();
        for (uri, diags) in self.drain_diagnostic_publishes() {
            result.insert(uri, diags);
        }
        result
    }

    /// Every buffered `publishDiagnostics` as `(uri, diagnostics)`, in arrival
    /// order, keeping repeated publishes for the same URI.
    pub fn drain_diagnostic_publishes(&mut self) -> Vec<(String, Vec<Value>)> {
        let mut result = Vec::new();
        for (method, params) in self.drain_notifications() {
            if method == "textDocument/publishDiagnostics" {
                let uri = params["uri"]
                    .as_str()
                    .expect("publishDiagnostics missing uri")
                    .to_string();
                let diags = params["diagnostics"]
                    .as_array()
                    .cloned()
                    .expect("publishDiagnostics missing diagnostics array");
                result.push((uri, diags));
            }
        }
        result
    }

    pub async fn shutdown(mut self) {
        let result = self
            .request_without_params("shutdown")
            .await
            .expect("LSP shutdown request failed");
        assert!(
            result.is_null(),
            "LSP shutdown response must be null, got {result}"
        );
        self.notify("exit", serde_json::json!(null))
            .await
            .expect("LSP exit notification failed");
        // Drop writer to signal EOF
        self.writer.take();

        let child = &mut self.child;
        // A timeout is a failed lifecycle contract, not successful cleanup.
        let status =
            match tokio::time::timeout(tokio::time::Duration::from_secs(3), child.wait()).await {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => panic!("failed to wait for al-lsp shutdown: {error}"),
                Err(_) => {
                    let kill_error = child.kill().await.err();
                    panic!(
                        "al-lsp did not exit within 3 seconds after shutdown/exit{}",
                        kill_error
                            .map(|error| format!("; forced kill also failed: {error}"))
                            .unwrap_or_default()
                    );
                }
            };
        assert!(
            status.success(),
            "al-lsp exited unsuccessfully after shutdown: {status}"
        );
    }
}

/// Terminates the child when a test exits without calling `shutdown()`.
impl Drop for LspClient {
    fn drop(&mut self) {
        let child = &mut self.child;
        if let Err(e) = child.start_kill() {
            tracing::warn!(error = %e, "LspClient::drop: start_kill failed; child may be a zombie");
        }
    }
}

impl LspClient {
    /// The server's `initialize` response (`capabilities` under `result`).
    pub fn initialize_result(&self) -> &Value {
        &self.initialize_result
    }

    /// Send any request and return its result. For requests the typed helpers
    /// do not cover (codeAction with diagnostics, workspace/diagnostic).
    pub async fn raw_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request(method, params).await
    }

    /// Keep server messages visible to tests even after answering a request.
    async fn receive(
        &mut self,
        method: String,
        mut params: Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let req_id = params
            .as_object_mut()
            .and_then(|map| map.remove("__server_req_id__"));
        if let Some(req_id) = req_id {
            let result = editor_reply(&method, &params, self.button.as_deref());
            let reply = serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "result": result });
            let writer = self
                .writer
                .as_mut()
                .ok_or("writer closed while replying to a server request")?;
            send_message(writer, &reply).await?;
        }
        self.buffered_notifications.push_back((method, params));
        Ok(())
    }

    /// Press the named button on each later message that offers it.
    pub fn press(&mut self, title: &str) {
        self.button = Some(title.to_string());
    }

    /// Wait for a startup prompt, including one already answered during
    /// initialization. As in initialize, a client with no button dismisses it.
    pub async fn wait_for_prompt(
        &mut self,
        action: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let deadline = tokio::time::Instant::now() + request_timeout();
        let mut checked = 0;
        loop {
            for (method, params) in self.buffered_notifications.iter().skip(checked) {
                if method == "window/showMessageRequest"
                    && params["actions"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item["title"] == action))
                {
                    return Ok(params.clone());
                }
            }
            checked = self.buffered_notifications.len();
            let (method, params) = tokio::time::timeout_at(deadline, self.notifications.recv())
                .await
                .map_err(|_| format!("timeout waiting for prompt offering {action}"))?
                .ok_or("notification channel closed")?;
            self.receive(method, params).await?;
        }
    }

    /// Execute a command and keep requests such as window/showDocument
    /// available through [`Self::drain_notifications`].
    pub async fn execute_command_answering_requests(
        &mut self,
        command: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request(
            "workspace/executeCommand",
            serde_json::json!({ "command": command, "arguments": arguments }),
        )
        .await
    }

    /// Build a file:// URI from a relative path. Public for test assertions.
    pub fn file_uri(&self, relative_path: &str) -> String {
        let path = if relative_path.is_empty() {
            self.root_path.clone()
        } else {
            self.root_path.join(relative_path)
        };
        url::Url::from_file_path(path)
            .expect("the harness root is absolute")
            .into()
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request_with_optional_params(method, Some(params))
            .await
    }

    /// Send a JSON-RPC request whose contract has no `params` member.
    ///
    /// JSON-RPC distinguishes an omitted member from `"params": null`, and
    /// tower-lsp rejects the latter for parameterless LSP methods such as
    /// `shutdown`.
    async fn request_without_params(
        &mut self,
        method: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request_with_optional_params(method, None).await
    }

    /// Send now, then allow other requests and editor notifications to
    /// overtake the reply. Use finish_request to read it by JSON-RPC id.
    pub async fn begin_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<PendingRequest, Box<dyn std::error::Error>> {
        self.send_request(method, Some(params)).await
    }

    /// Wait for a queued reply, servicing editor callbacks as usual.
    pub async fn finish_request(
        &mut self,
        request: PendingRequest,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.await_response(request, request_timeout(), "AL_TEST_REQUEST_TIMEOUT_MS")
            .await
    }

    async fn request_with_optional_params(
        &mut self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let request = self.send_request(method, params).await?;
        self.finish_request(request).await
    }

    /// Cancel immediately after writing the request. Return the full reply so
    /// the caller can distinguish a cancellation from any other JSON-RPC error.
    pub async fn request_then_cancel(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let request = self.begin_request(method, params).await?;
        self.cancel_request(request.id()).await?;
        self.await_response_raw(request, request_timeout(), "AL_TEST_REQUEST_TIMEOUT_MS")
            .await
    }

    async fn send_request(
        &mut self,
        method: &str,
        params: Option<Value>,
    ) -> Result<PendingRequest, Box<dyn std::error::Error>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method
        });
        if let Some(params) = params {
            msg["params"] = params;
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let request = PendingRequest {
            id,
            method: method.to_owned(),
            rx,
            pending: self.pending.clone(),
        };
        let writer = self.writer.as_mut().ok_or("writer closed")?;
        send_message(writer, &msg).await?;
        Ok(request)
    }

    async fn await_response(
        &mut self,
        request: PendingRequest,
        timeout: tokio::time::Duration,
        timeout_setting: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let response = self
            .await_response_raw(request, timeout, timeout_setting)
            .await?;
        if let Some(error) = response.get("error") {
            return Err(format!("LSP error: {}", error).into());
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn await_response_raw(
        &mut self,
        mut request: PendingRequest,
        timeout: tokio::time::Duration,
        timeout_setting: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        if !Arc::ptr_eq(&self.pending, &request.pending) {
            return Err("request belongs to another LSP client".into());
        }
        let id = request.id;
        let method = &request.method;
        let deadline = tokio::time::Instant::now() + timeout;
        let response = loop {
            tokio::select! {
                answer = &mut request.rx => break answer.map_err(|_| "channel closed")?,
                Some((method, params)) = self.notifications.recv() => {
                    self.receive(method, params).await?;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(format!(
                        "timeout waiting for response to {method} (id={id}); \
                         set {timeout_setting} to extend"
                    )
                    .into());
                }
            }
        };
        Ok(response)
    }

    /// Send the LSP `$/cancelRequest` notification with the given
    /// JSON-RPC request id. Used by cancellation tests; tower-lsp drops the
    /// pending future for the matching id (cancels_pending_requests in
    /// tower-lsp 0.20 service.rs).
    pub async fn cancel_request(&mut self, id: i64) -> Result<(), Box<dyn std::error::Error>> {
        self.notify("$/cancelRequest", serde_json::json!({ "id": id }))
            .await
    }

    /// Peek the next request ID that `request()` would assign,
    /// without incrementing. Tests that want to cancel an in-flight
    /// request need to know its id ahead of time.
    pub fn peek_next_request_id(&self) -> i64 {
        self.next_id.load(Ordering::SeqCst)
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });

        let writer = self.writer.as_mut().ok_or("writer closed")?;
        send_message(writer, &msg).await?;
        Ok(())
    }
}

/// Simulate the editor's protocol replies without launching a host editor.
/// A requested location is recorded for inspection. Workspace edits are
/// declined because the harness has no writable editor model to apply them to.
fn editor_reply(method: &str, params: &Value, button: Option<&str>) -> Value {
    match method {
        "window/showDocument" => serde_json::json!({
            "success": params["uri"].as_str().is_some_and(|uri| url::Url::parse(uri).is_ok())
        }),
        "window/showMessageRequest" => button
            .and_then(|button| {
                params["actions"]
                    .as_array()?
                    .iter()
                    .find(|action| action["title"] == button)
            })
            .cloned()
            .unwrap_or(Value::Null),
        "workspace/applyEdit" => serde_json::json!({ "applied": false }),
        "workspace/configuration" => {
            Value::Array(vec![
                Value::Null;
                params["items"].as_array().map_or(0, Vec::len)
            ])
        }
        // Progress creation and dynamic capability registration return null.
        _ => Value::Null,
    }
}

async fn send_message(
    writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    msg: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let body = serde_json::to_string(msg)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(body.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// Read JSON-RPC messages from the transport and dispatch them.
///
/// Generic over the reader type so both stdio (`BufReader<ChildStdout>`) and
/// socket (`BufReader<OwnedReadHalf>`) use the same code with zero dynamic dispatch.
///
/// Exposed as `pub` so `transport.rs` tests can drive it directly without a
/// copy-paste duplicate.
pub async fn read_loop(
    mut reader: impl tokio::io::AsyncBufRead + Unpin,
    pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>>,
    notif_tx: mpsc::Sender<(String, Value)>,
) {
    let mut header_buf = String::new();

    loop {
        let mut content_length: Option<usize> = None;
        loop {
            header_buf.clear();
            match reader.read_line(&mut header_buf).await {
                Ok(0) => return, // EOF
                Ok(_) => {}
                Err(_) => return,
            }

            let line = header_buf.trim();
            if line.is_empty() {
                break;
            }

            if let Some(len_str) = line.strip_prefix("Content-Length: ") {
                content_length = len_str.parse().ok(); // non-numeric Content-Length is skipped (handled below)
            }
        }

        let content_length = match content_length {
            Some(len) => len,
            None => continue,
        };

        // Guard against pathological / malicious headers — a corrupt
        // Content-Length: 4294967295 would otherwise allocate ~4 GiB
        // before we ever look at the bytes. 64 MiB is well above any
        // legitimate LSP message we have ever observed (largest real
        // payloads are document-symbol responses on huge files, ~5 MiB).
        const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
        if content_length > MAX_BODY_BYTES {
            eprintln!(
                "al-test-harness read_loop: Content-Length {content_length} exceeds {MAX_BODY_BYTES} cap, dropping connection"
            );
            return;
        }

        let mut body = vec![0u8; content_length];
        match tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await {
            Ok(_) => {}
            Err(_) => return,
        }

        let msg: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Dispatch: server request (id+method), response (id only), notification (method only)
        if msg.get("method").is_some() && msg.get("id").is_some() {
            // Server-to-client request (e.g. window/showMessageRequest).
            // Embed the request id into params so the receiver can send a reply.
            let method = msg["method"].as_str().unwrap_or("").to_string();
            let id_value = msg["id"].clone();
            let base_params = msg.get("params").cloned().unwrap_or(Value::Null);
            let params_with_id = match base_params {
                Value::Object(mut map) => {
                    map.insert("__server_req_id__".to_string(), id_value);
                    Value::Object(map)
                }
                _ => serde_json::json!({ "__server_req_id__": id_value }),
            };
            // try_send so a slow consumer can't backpressure the reader.
            if let Err(e) = notif_tx.try_send((method, params_with_id)) {
                tracing::warn!(error = ?e, "harness: dropping server-request notification (channel full)");
            }
        } else if let Some(id) = msg.get("id").and_then(|v| v.as_i64()) {
            // Response to a client request (has id, no method)
            let mut pending = pending.lock().await;
            if let Some(tx) = pending.remove(&id) {
                let _ = tx.send(msg);
            }
        } else if msg.get("id").is_some() && msg.get("method").is_none() {
            // A response carries a non-numeric id (LSP allows string
            // ids per JSON-RPC 2.0 §5). The harness only ever issues numeric
            // ids so a string id here means the server echoed one we didn't
            // send — which is a server bug. Log loudly so a future server
            // change that accidentally rewrites ids surfaces immediately.
            tracing::warn!(
                id = ?msg.get("id"),
                "harness: dropped response with non-numeric id — server returned an id we never issued"
            );
        } else if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
            // Notification from server (has method, no id)
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            if let Err(e) = notif_tx.try_send((method.to_string(), params)) {
                tracing::warn!(error = ?e, method, "harness: dropping server notification (channel full)");
            }
        }
    }
}

/// Per-request timeout, configurable via `AL_TEST_REQUEST_TIMEOUT_MS`.
///
/// Defaults to 10 s.
fn request_timeout() -> tokio::time::Duration {
    let ms = std::env::var("AL_TEST_REQUEST_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(10_000);
    tokio::time::Duration::from_millis(ms)
}

/// Diagnostic-publish wait, configurable via `AL_TEST_DIAG_TIMEOUT_MS`.
/// Defaults to 5 s.
fn diag_wait_timeout() -> tokio::time::Duration {
    let ms = std::env::var("AL_TEST_DIAG_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5_000);
    tokio::time::Duration::from_millis(ms)
}

/// An outstanding JSON-RPC request. Dropping the handle stops listening
/// locally. To cancel work on the server, send cancel_request with its id.
#[must_use = "read the response with LspClient::finish_request"]
pub struct PendingRequest {
    id: i64,
    method: String,
    rx: tokio::sync::oneshot::Receiver<Value>,
    pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>>,
}

impl PendingRequest {
    pub fn id(&self) -> i64 {
        self.id
    }
}

// Remove the pending entry on every exit path, including write errors and
// futures dropped on timeout. The reader removes it first on success.
impl Drop for PendingRequest {
    fn drop(&mut self) {
        // Drop cannot await a Tokio mutex. Remove synchronously when
        // uncontended, otherwise hand cleanup to the active runtime.
        if let Ok(mut guard) = self.pending.try_lock() {
            guard.remove(&self.id);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pending = self.pending.clone();
            let id = self.id;
            handle.spawn(async move {
                pending.lock().await.remove(&id);
            });
        }
    }
}

#[cfg(all(test, unix))]
mod prompt_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn prompt_answered_during_initialization_is_not_answered_twice() {
        check_prompt_reply(true).await;
    }

    #[tokio::test]
    async fn prompt_received_while_waiting_for_diagnostics_is_answered_once() {
        check_prompt_reply(false).await;
    }

    async fn check_prompt_reply(answer_during_init: bool) {
        let dir = tempfile::tempdir().unwrap();
        let params = json!({"message": "Download now?", "actions": [{"title": "From NuGet"}]});
        let prompt = json!({
            "jsonrpc": "2.0", "id": "ask-7", "method": "window/showMessageRequest", "params": params
        });
        let uri = "file:///fixture/Route.al";
        let diagnostics = json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "version": 1, "diagnostics": []}
        });
        let mut input = Vec::new();
        send_message(&mut input, &prompt).await.unwrap();
        send_message(&mut input, &diagnostics).await.unwrap();
        std::fs::write(dir.path().join("input"), input).unwrap();

        // Replay both frames in order and record every reply through EOF.
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "cat input; cat > replies"])
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut client = LspClient::from_transport(
            child.stdin.take().unwrap(),
            BufReader::new(child.stdout.take().unwrap()),
            child,
            dir.path().into(),
        );
        if answer_during_init {
            let (method, params) = client.notifications.recv().await.unwrap();
            client.receive(method, params).await.unwrap();
        }
        assert!(
            client
                .wait_for_diagnostics(uri, 1, diag_wait_timeout())
                .await
        );
        let first = client.wait_for_prompt("From NuGet").await.unwrap();
        let second = client.wait_for_prompt("From NuGet").await.unwrap();
        drop(client.writer.take());
        assert!(client.child.wait().await.unwrap().success());

        let mut expected = Vec::new();
        let reply = json!({"jsonrpc": "2.0", "id": "ask-7", "result": null});
        send_message(&mut expected, &reply).await.unwrap();
        assert_eq!(std::fs::read(dir.path().join("replies")).unwrap(), expected);
        assert_eq!(first, params);
        assert_eq!(second, params);
    }
}

#[cfg(test)]
mod staleness_tests {
    use super::linked_crates;
    use std::path::PathBuf;

    #[test]
    fn explicit_cli_and_editor_pins_win_over_the_current_cargo_build() {
        let selected = |name| {
            super::resolve_workspace_binary(name, |key| match key {
                "AL_LSP_BIN" => Some("control build/al-lsp".into()),
                "AL_EXPLORER_BIN" => Some("control build/al-explorer".into()),
                _ => None,
            })
        };
        assert_eq!(selected("al-lsp"), PathBuf::from("control build/al-lsp"));
        assert_eq!(
            selected("al-explorer"),
            PathBuf::from("control build/al-explorer")
        );
    }

    #[test]
    fn editor_answers_declare_what_was_shown_or_applied() {
        use super::editor_reply;
        use serde_json::{json, Value};
        let reply = |method, params| editor_reply(method, &params, Some("Open"));
        let params =
            json!({"uri": "file:///test/doctor.txt", "actions": [{"title": "Open", "id": 1}]});
        assert_eq!(
            reply("window/showDocument", params.clone()),
            json!({"success": true})
        );
        assert_eq!(
            reply("window/showDocument", json!({})),
            json!({"success": false})
        );
        assert_eq!(
            reply("window/showMessageRequest", params.clone()),
            json!({"title": "Open", "id": 1})
        );
        assert_eq!(
            reply("workspace/applyEdit", params.clone()),
            json!({"applied": false})
        );
        assert_eq!(
            reply("workspace/configuration", json!({"items": [{},{}]})),
            json!([null, null])
        );
        assert_eq!(reply("window/workDoneProgress/create", params), Value::Null);
    }

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|crates| crates.parent())
            .expect("workspace root")
            .to_path_buf()
    }

    #[test]
    fn al_lsp_links_its_dependencies_transitively_but_not_al_explorer() {
        let linked = linked_crates(&workspace_root(), "al-lsp").expect("al-lsp is a crate");
        assert!(linked.contains("al-lsp"));
        assert!(linked.contains("al-analysis"), "direct dependency");
        assert!(linked.contains("al-syntax"), "reached through al-analysis");
        assert!(!linked.contains("al-explorer"), "{linked:?}");
        assert!(!linked.contains("al-test-harness"), "{linked:?}");
    }

    #[test]
    fn al_explorer_does_not_link_al_lsp() {
        let linked =
            linked_crates(&workspace_root(), "al-explorer").expect("al-explorer is a crate");
        assert!(linked.contains("al-compile"));
        assert!(!linked.contains("al-lsp"), "{linked:?}");
    }

    #[test]
    fn an_unknown_binary_falls_back_to_every_crate() {
        assert!(linked_crates(&workspace_root(), "no-such-crate").is_none());
    }
}
