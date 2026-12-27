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
mod protocol;
mod test_env;

pub use daemon_reaper::{reap_tracked_daemons, track_project_daemon};
pub use test_env::isolate as isolate_test_environment;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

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

fn find_binary() -> PathBuf {
    // Every test that starts a binary asks for its path first, so this is
    // where the process gets its private XDG directories.
    test_env::isolate();
    // Explicit override wins. The harness starts al-lsp as a subprocess, so a
    // coverage run must point this at its instrumented build for that process to
    // be counted; CI / Zed packaging can also pin an exact path here.
    if let Some(path) = std::env::var_os("AL_LSP_BIN") {
        return PathBuf::from(path);
    }

    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let workspace_root = PathBuf::from(manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let binary_name = format!("al-lsp{}", std::env::consts::EXE_SUFFIX);
    for (target, profile) in target_dirs(&workspace_root) {
        let candidate = target.join(profile).join(&binary_name);
        if candidate.exists() {
            assert_binary_is_current(&candidate, &workspace_root);
            return candidate;
        }
    }

    PathBuf::from(binary_name)
}

/// Locate a built workspace binary by name — `target/debug` then
/// `target/release`, falling back to the bare name (PATH lookup). Used by the
/// e2e smoke tests that spawn `al-lsp mcp` and `al-explorer` as subprocesses.
pub fn workspace_binary(name: &str) -> PathBuf {
    test_env::isolate();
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
    find_binary()
}

/// Path to the built `al-explorer` CLI/TUI binary.
pub fn al_explorer_binary() -> PathBuf {
    workspace_binary("al-explorer")
}

/// Stop any daemon already serving `project_dir`, so the next CLI call starts a
/// fresh one from the current `target/debug/al-lsp`.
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
    buffered_notifications: Vec<(String, Value)>,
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
        let binary = find_binary();
        let root_path = project_root.as_ref().to_path_buf();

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

        client.initialize_result = client.initialize(snippet_support).await?;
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
            buffered_notifications: Vec::new(),
            root_path,
            open_docs: HashMap::new(),
            button: None,
            initialize_result: Value::Null,
        }
    }

    async fn initialize(
        &mut self,
        snippet_support: bool,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let root_uri = format!("file://{}", self.root_path.display());
        let params = serde_json::json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {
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
            },
            "workspaceFolders": [{
                "uri": root_uri,
                "name": self.root_path.file_name().and_then(|n| n.to_str()).unwrap_or("project")
            }]
        });

        let result = self.request("initialize", params).await?;

        // Send initialized notification — triggers async workspace init
        self.notify("initialized", serde_json::json!({})).await?;

        // Wait for workspace initialization by polling workspace/symbol.
        // The server loads packages asynchronously; completions/hover won't work
        // until symbols are available. We probe until we get results or timeout.
        //
        // Timeout is configurable via `AL_TEST_INIT_TIMEOUT` (seconds). Defaults to
        // 60s — large AL projects with many .app dependencies can take >30s to index.
        let init_timeout_secs = std::env::var("AL_TEST_INIT_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60);
        let deadline =
            tokio::time::Instant::now() + tokio::time::Duration::from_secs(init_timeout_secs);
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

            // Auto-dismiss server-to-client requests that arrive during init.
            // The server blocks on window/showMessageRequest (e.g. "download packages?")
            // until it receives a response; reply with null so we don't deadlock.
            while let Ok((method, params)) = self.notifications.try_recv() {
                self.receive(method, params).await?;
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Timed out after {init_timeout_secs}s waiting for workspace init \
                     (workspace/symbol returned empty); set AL_TEST_INIT_TIMEOUT to extend"
                )
                .into());
            }
            // Use empty query to check if any workspace symbols are loaded.
            // Track the id before the request so we can clean up the pending
            // entry if the request times out (avoids a pending-map leak).
            let probe_id = self.next_id.load(Ordering::SeqCst);
            let probe = self
                .request("workspace/symbol", serde_json::json!({ "query": "" }))
                .await;
            match probe {
                Ok(val) => {
                    if let Some(arr) = val.as_array() {
                        if !arr.is_empty() {
                            break; // Workspace has scanned files
                        }
                    }
                }
                Err(_) => {
                    // On timeout or error the oneshot sender is dropped but the
                    // pending map entry may still hold the id.  Remove it so the
                    // slot does not leak across iterations.
                    self.pending.lock().await.remove(&probe_id);
                }
            }
        }

        Ok(result)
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
        let version = 1;
        self.open_docs.insert(uri.clone(), version);

        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": "al",
                "version": version,
                "text": content
            }
        });

        let started = tokio::time::Instant::now();
        self.notify("textDocument/didOpen", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didOpen notify failed for {uri}: {error}")
            });
        if self.wait_for_diagnostics(&uri, version, timeout).await {
            Some(started.elapsed())
        } else {
            None
        }
    }

    /// Send a text change to an already-open file (simulates Zed keystroke).
    ///
    /// Uses `TextDocumentSyncKind::Full` — sends the complete new content,
    /// exactly as Zed does. Increments the document version and waits for
    /// `publishDiagnostics` to confirm the server processed the change.
    pub async fn change_file(&mut self, relative_path: &str, new_content: &str) {
        let uri = self.file_uri(relative_path);
        let version = self.open_docs.get(&uri).copied().unwrap_or(1) + 1;
        self.open_docs.insert(uri.clone(), version);

        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "version": version
            },
            "contentChanges": [{
                "text": new_content
            }]
        });

        self.notify("textDocument/didChange", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didChange notify failed for {uri}: {error}")
            });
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
        let version = self.open_docs.get(&uri).copied().unwrap_or(1) + 1;
        self.open_docs.insert(uri.clone(), version);

        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "version": version
            },
            "contentChanges": [{
                "text": new_content
            }]
        });

        self.notify("textDocument/didChange", params)
            .await
            .unwrap_or_else(|error| {
                panic!("textDocument/didChange (no_wait) notify failed for {uri}: {error}")
            });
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
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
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
        let uri = self.file_uri(relative_path);
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": start_line, "character": 0 },
                "end": { "line": end_line, "character": 0 }
            }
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

    /// Includes notifications buffered by internal waits (e.g. `open_file`).
    pub fn drain_notifications(&mut self) -> Vec<(String, Value)> {
        let mut result = std::mem::take(&mut self.buffered_notifications);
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

    /// Keep a message from the server, and answer it when it is a request: with
    /// the button [`press`](Self::press) named, or with null.
    async fn receive(
        &mut self,
        method: String,
        mut params: Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let req_id = params
            .as_object_mut()
            .and_then(|map| map.remove("__server_req_id__"));
        if let Some(req_id) = req_id {
            let button = self.button.as_deref().and_then(|button| {
                let actions = params["actions"].as_array()?;
                actions.iter().find(|action| action["title"] == button)
            });
            let reply = serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "result": button });
            let writer = self
                .writer
                .as_mut()
                .ok_or("writer closed while replying to a server request")?;
            send_message(writer, &reply).await?;
        }
        self.buffered_notifications.push((method, params));
        Ok(())
    }

    /// Press the button `title` on each later message that offers it, while
    /// [`execute_command_answering_requests`](Self::execute_command_answering_requests) runs.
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
            for (method, params) in &self.buffered_notifications[checked..] {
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

    /// `workspace/executeCommand` for a command that asks the editor to do
    /// something (`window/showDocument`, `window/showMessageRequest`) and waits
    /// for the answer. Each such server request is answered with a null result,
    /// as an editor that shows the document would, so the command completes.
    /// The requests stay in [`drain_notifications`](Self::drain_notifications).
    pub async fn execute_command_answering_requests(
        &mut self,
        command: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "workspace/executeCommand",
            "params": { "command": command, "arguments": arguments },
        });
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let cleanup = scopeguard_remove(self.pending.clone(), id);
        let writer = self.writer.as_mut().ok_or("writer closed")?;
        send_message(writer, &msg).await?;

        let deadline = tokio::time::Instant::now() + request_timeout();
        let response = loop {
            tokio::select! {
                answer = &mut rx => break answer.map_err(|_| "channel closed")?,
                Some((method, params)) = self.notifications.recv() => {
                    self.receive(method, params).await?;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(format!(
                        "timeout waiting for response to {command} (id={id}); \
                         set AL_TEST_REQUEST_TIMEOUT_MS to extend"
                    )
                    .into());
                }
            }
        };
        drop(cleanup);
        if let Some(error) = response.get("error") {
            return Err(format!("LSP error: {}", error).into());
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Build a file:// URI from a relative path. Public for test assertions.
    pub fn file_uri(&self, relative_path: &str) -> String {
        let full_path = self.root_path.join(relative_path);
        // Encode bytes that would otherwise mis-parse in a URI path, matching
        // tower-lsp Url's encoding closely enough for assertion equality. Path
        // separators ('/') and unreserved characters pass through; everything
        // else is percent-encoded.
        //
        let path_str = full_path
            .to_str()
            .expect("test harness paths must be valid UTF-8");
        let mut encoded = String::new();
        for b in path_str.bytes() {
            let unreserved = b.is_ascii_alphanumeric()
                || b == b'-'
                || b == b'_'
                || b == b'.'
                || b == b'~'
                || b == b'/';
            if unreserved {
                encoded.push(b as char);
            } else {
                encoded.push_str(&format!("%{:02X}", b));
            }
        }
        format!("file://{}", encoded)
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

    async fn request_with_optional_params(
        &mut self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let response = self.request_response(method, params, false).await?;
        if let Some(error) = response.get("error") {
            return Err(format!("LSP error: {}", error).into());
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Cancel immediately after writing the request. Return the full reply so
    /// the caller can distinguish a cancellation from any other JSON-RPC error.
    pub async fn request_then_cancel(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request_response(method, Some(params), true).await
    }

    async fn request_response(
        &mut self,
        method: &str,
        params: Option<Value>,
        cancel: bool,
    ) -> Result<Value, Box<dyn std::error::Error>> {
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

        // Remove the pending entry on every exit path, including write failure,
        // timeout, channel close, and LSP error.
        let pending_ref = self.pending.clone();
        let cleanup = scopeguard_remove(pending_ref, id);

        let writer = self.writer.as_mut().ok_or("writer closed")?;
        send_message(writer, &msg).await?;
        if cancel {
            self.cancel_request(id).await?;
        }

        let response = tokio::time::timeout(request_timeout(), rx)
            .await
            .map_err(|_| {
                format!(
                    "timeout waiting for response to {method} (id={id}); \
                     set AL_TEST_REQUEST_TIMEOUT_MS to extend"
                )
            })?
            .map_err(|_| "channel closed")?;

        // Successful response — read_loop already removed the entry; the
        // cleanup guard's idempotent `.remove(&id)` then becomes a no-op.
        drop(cleanup);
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

/// Returns a guard whose `Drop` removes the pending-request
/// entry from the shared map, so that EVERY exit path — write failure,
/// timeout, channel close, LSP error, panic in the calling test — drains
/// the map. Only the happy path triggers a no-op (the read_loop already
/// removed the entry by the time the guard fires; `pending.remove(&id)`
/// for an absent id is fine).
fn scopeguard_remove(
    pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>>,
    id: i64,
) -> impl Drop {
    struct Guard {
        pending: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<Value>>>>,
        id: i64,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            // `Drop` cannot await a Tokio mutex. Remove synchronously when
            // uncontended; otherwise hand cleanup to the active runtime.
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
    Guard { pending, id }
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
