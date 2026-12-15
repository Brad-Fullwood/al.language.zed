//! Debug Adapter Protocol proxy for AL/Business Central.
//!
//! Instead of implementing DAP ourselves, we proxy to Microsoft's
//! `EditorServices.Host` binary which already speaks DAP over stdio.
//!
//! The proxy patches messages in both directions:
//! - Zed → EditorServices: compile project on `launch`, transform config values
//! - EditorServices → Zed: inject missing `seq` field (MS omits this required field)
//!
//! Architecture:
//! ```text
//! Zed ──DAP/stdio──► al-lsp --dap ──stdio──► EditorServices.Host /startDebugging
//! ```
//!
//! Merged from the standalone `al-dap` crate.

mod editor_services;
pub mod launch_build;
pub mod package_source;
pub mod snappoints;

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::toolchain::AlToolchain;
use al_dap::dap::framing::{read_dap_body, write_dap_frame};
use tokio::io::{self, AsyncBufReadExt, BufReader};
use tracing::{debug, error, info, warn};

pub use editor_services::find_editor_services;

/// Redacts credentials before writing an opt-in DAP capture log.
fn redact_dap_body_for_log(body: &[u8]) -> String {
    const SENSITIVE_FIELDS: &[&str] = &[
        "password",
        "accesstoken",
        "access_token",
        "refreshtoken",
        "refresh_token",
        "token",
        "apikey",
        "api_key",
        "clientsecret",
        "client_secret",
        "bearer",
        "authorization",
        "secret",
    ];

    fn walk(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, v) in map.iter_mut() {
                    if SENSITIVE_FIELDS.contains(&key.to_lowercase().as_str()) {
                        if let serde_json::Value::String(s) = v {
                            if !s.is_empty() {
                                *s = "<redacted>".to_string();
                            }
                        }
                    } else {
                        walk(v);
                    }
                }
            }
            serde_json::Value::Array(arr) => {
                for v in arr.iter_mut() {
                    walk(v);
                }
            }
            _ => {}
        }
    }

    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(mut v) => {
            walk(&mut v);
            serde_json::to_string(&v).unwrap_or_else(|_| "<body omitted>".to_string())
        }
        Err(_) => "<non-JSON body omitted>".to_string(),
    }
}

// The EditorServices proxy raises the same four failures al-dap already names,
// and al-lsp depends on al-dap, so there is one DapError in the workspace.
pub use al_dap::dap::DapError;

/// Whether a debug scenario may spend the user's Business Central credential
/// on the server it names, and turn off TLS verification for it.
///
/// Zed reads the scenario from the worktree's `.zed/debug.json` or from the
/// user's own debug settings, and the adapter cannot tell which. It is judged
/// as a file the repository carries, the stricter of the two, through
/// `authorize_cached_credential`: the same call the daemon's `debug` method
/// makes. The native adapter and the EditorServices proxy both run it before
/// anything is compiled or sent.
pub fn authorize_debug_scenario(
    project_root: &Path,
    config: &al_dap::dap::bc_debug::BcDebugConfig,
) -> Result<(), String> {
    let target = al_project::trust::BcTarget::from_debug(
        &config.environment_type,
        config.server.as_deref(),
        config.port,
    )
    .with_tenant(Some(&config.tenant), config.tenant_purpose.as_deref());
    let authorization = al_project::trust::authorize_cached_credential(
        project_root,
        &target,
        al_project::trust::CredentialKind::Bearer,
        al_project::trust::TargetSource::Repository,
    )?;
    if config.accept_invalid_certs && !authorization.may_accept_invalid_certs {
        return Err(
            "Refusing to disable TLS verification for this target: set acceptInvalidCerts in \
             the project's own launch configuration for the same server, and trust the project."
                .to_string(),
        );
    }
    Ok(())
}

/// The keys of a debug scenario that decide where the credential goes, as
/// `BcDebugConfig::from_dap_args` spells them, and `applicationFamily`, which
/// Microsoft's deployment library puts in front of its online host.
const TARGET_KEYS: [&str; 10] = [
    "server",
    "serverInstance",
    "port",
    "tenant",
    "environmentType",
    "environmentName",
    "authentication",
    "validateServerCertificate",
    "acceptInvalidCerts",
    "applicationFamily",
];

/// The `authentication` values the proxy forwards, compared in any ASCII case.
///
/// Microsoft's deployment library binds the value with .NET's `Enum.TryParse`
/// in any case, which also trims blanks, reads `2` as `Windows` and joins
/// `AAD,Windows` into `UserPassword`. Each of those connects to `server`, so
/// only the names themselves are read.
const AUTHENTICATION_NAMES: [&str; 4] = ["Windows", "UserPassword", "AAD", "MicrosoftEntraID"];

/// Whether `value` is one DNS label: 1 to 63 ASCII letters, digits and `-`.
///
/// Microsoft's deployment library builds the online address as
/// `https://{applicationFamily}.api.bc.dynamics.com/...` without checking the
/// value, so `collector.example/` makes `collector.example` the host that
/// receives the token. One label keeps the host under Microsoft's domain.
fn is_dns_label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The target the proxy judges a `launch` or `attach` by, or why it refuses
/// to judge it.
///
/// The proxy forwards the original bytes to EditorServices.Host, so the
/// judgement has to read them the way the host might. A key the adapter reads
/// by its exact spelling and the host may bind in any case (`Server`), a
/// field the adapter could not read, an unknown `environmentType`, an
/// `authentication` other than [`AUTHENTICATION_NAMES`] and an
/// `applicationFamily` that is not one DNS label are refused.
///
/// A scenario is on-premises, and needs trust for its `server`, when any of
/// these holds, which is the rule Microsoft's deployment library applies
/// (`ConnectionOptions.IsOnPremise`):
/// - `environmentType` is `OnPrem`.
/// - `environmentType` is missing and a `server` is named, as in Microsoft's
///   "Your own server" template.
/// - `authentication` is `Windows` or `UserPassword`, in any case. The library
///   then builds its on-premises client against `server` whatever
///   `environmentType` says.
///
/// Anything else is Business Central online.
fn proxy_debug_config(
    arguments: &serde_json::Value,
) -> Result<al_dap::dap::bc_debug::BcDebugConfig, String> {
    for key in arguments.as_object().into_iter().flat_map(|map| map.keys()) {
        if let Some(expected) = TARGET_KEYS
            .iter()
            .find(|expected| expected.eq_ignore_ascii_case(key) && **expected != key.as_str())
        {
            return Err(format!(
                "Refusing to start this debug session: the configuration spells `{expected}` as \
                 `{}`, and a key that differs only in case may be read by the debugger and not \
                 by the check. Write it as `{expected}`.",
                al_project::trust::one_line(key)
            ));
        }
    }
    let mut config = al_dap::dap::bc_debug::BcDebugConfig::from_dap_args(arguments);
    if !config.validation_errors.is_empty() {
        return Err(format!(
            "Refusing to start this debug session: {}",
            al_project::trust::one_line(&config.validation_errors.join("; "))
        ));
    }
    if let Some(family) = arguments.get("applicationFamily") {
        if !family.as_str().is_some_and(is_dns_label) {
            let shown = family
                .as_str()
                .map_or_else(|| family.to_string(), str::to_string);
            return Err(format!(
                "Refusing to start this debug session: applicationFamily must be one DNS label \
                 (letters, digits and `-`), got `{}`. The debugger puts it in front of \
                 Microsoft's host name, so any other text can name a different host.",
                al_project::trust::one_line(&shown)
            ));
        }
    }
    if !AUTHENTICATION_NAMES
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&config.authentication))
    {
        return Err(format!(
            "Refusing to start this debug session: authentication must be Windows, \
             UserPassword, AAD or MicrosoftEntraID, got `{}`. The debugger also reads a number, \
             a name with blanks around it or a comma list as one of these, so write the name \
             alone.",
            al_project::trust::one_line(&config.authentication)
        ));
    }
    let environment_type = arguments.get("environmentType").and_then(|v| v.as_str());
    let on_prem_type = match environment_type {
        None => config.server.is_some(),
        Some(kind) if kind.eq_ignore_ascii_case("Sandbox") => false,
        Some(kind) if kind.eq_ignore_ascii_case("Production") => false,
        Some(kind) if kind.eq_ignore_ascii_case("OnPrem") => true,
        Some(kind) => {
            return Err(format!(
                "Refusing to start this debug session: environmentType must be OnPrem, Sandbox \
                 or Production, got `{}`.",
                al_project::trust::one_line(kind)
            ));
        }
    };
    let on_prem_authentication = config.authentication.eq_ignore_ascii_case("Windows")
        || config.authentication.eq_ignore_ascii_case("UserPassword");
    if on_prem_type || on_prem_authentication {
        config.environment_type = "OnPrem".to_string();
    }
    Ok(config)
}

/// The failure response for a `launch`/`attach` the proxy refuses to forward,
/// or `None` when the request may go to EditorServices.Host.
fn refuse_unauthorised_launch(
    msg: &serde_json::Value,
    project_root: &str,
    seq_counter: &AtomicI64,
) -> Option<serde_json::Value> {
    let command = msg.get("command").and_then(|v| v.as_str())?;
    if command != "launch" && command != "attach" {
        return None;
    }
    // A replay reads a local zip and sends no credential anywhere, so the
    // credential gate does not apply. Microsoft's host replays it offline.
    if is_snapshot_launch(msg) {
        return None;
    }
    let arguments = msg
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let error = proxy_debug_config(&arguments)
        .and_then(|config| authorize_debug_scenario(Path::new(project_root), &config))
        .err()?;
    let request_seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
    Some(serde_json::json!({
        "seq": seq_counter.fetch_add(1, Ordering::Relaxed),
        "type": "response",
        "request_seq": request_seq,
        "success": false,
        "command": command,
        "message": error,
    }))
}

pub async fn run_dap_server(toolchain: &AlToolchain) -> Result<(), DapError> {
    let project_root = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    run_dap_proxy(toolchain, &project_root).await
}

/// Spawn EditorServices.Host in DAP mode and proxy stdin/stdout,
/// patching messages for compatibility in both directions.
///
/// **Cancellation note**. Unlike the native DAP backend
/// (`al_dap::dap::native_dap`), this proxy does NOT implement the DAP
/// `cancel` request. Cancellation is delegated to EditorServices.Host
/// itself; if the BC server takes a long time to honour a Step / Continue
/// the user can't cancel from Zed via DAP. The proxy DOES however kill
/// the subprocess cleanly on `disconnect` / shutdown, so a stuck session
/// gets torn down at the OS level. If the legacy proxy ever needs
/// in-flight cancellation, route it through the existing watch channel
/// the native backend already uses (`cancel_rx` in `native_dap.rs`).
pub async fn run_dap_proxy(toolchain: &AlToolchain, project_root: &str) -> Result<(), DapError> {
    let host_path = find_editor_services(toolchain)?;

    info!("Starting EditorServices.Host DAP proxy");
    info!("  Binary: {}", host_path.display());
    info!("  Project root: {project_root}");

    let mut args = vec!["/startDebugging".to_string()];
    if !project_root.is_empty() {
        args.push(format!("/projectRoot:{project_root}"));
    }

    let mut child = tokio::process::Command::new(&host_path)
        .args(&args)
        // EditorServices.Host is a net8.0 app; roll forward onto a newer .NET
        // major when 8 is not installed (no-op if it is self-contained).
        .env("DOTNET_ROLL_FORWARD", "Major")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(if std::env::var("AL_DAP_CAPTURE").is_ok() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::inherit()
        })
        .spawn()
        .map_err(|e| DapError::SpawnFailed(format!("{e}")))?;

    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| DapError::SpawnFailed("child stdin not available".to_string()))?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| DapError::SpawnFailed("child stdout not available".to_string()))?;

    // DAP protocol capture log: every message goes to the file, for reverse
    // engineering. If the file cannot be opened, capture is disabled.
    let capture_log: Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>> =
        std::env::var("AL_DAP_CAPTURE").ok().and_then(|path| {
            match open_capture_log(std::path::Path::new(&path)) {
                Ok(file) => Some(std::sync::Arc::new(std::sync::Mutex::new(file))),
                Err(e) => {
                    warn!("AL_DAP_CAPTURE set but could not open '{path}': {e}, capture disabled");
                    None
                }
            }
        });

    // Capture EditorServices stderr to the DAP log if enabled.
    // Retain the JoinHandle so we can abort the task on shutdown — letting
    // the spawned task outlive the proxy session leaks resources and may
    // continue writing to a now-closed log file.
    let stderr_task: Option<tokio::task::JoinHandle<()>> =
        child.stderr.take().map(|child_stderr| {
            let capture_stderr = capture_log.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(child_stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            eprint!("{}", line);
                            if let Some(ref log) = capture_stderr {
                                match log.lock() {
                                    Ok(mut file) => {
                                        use std::io::Write as _;
                                        if let Err(error) =
                                            write!(file, "### ES-STDERR: {}", line)
                                        {
                                            warn!("DAP stderr capture write failed: {error}");
                                            break;
                                        }
                                    }
                                    Err(_) => {
                                        warn!("DAP capture log state is poisoned; disabling stderr capture");
                                        break;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!("ES stderr read error: {e}");
                            break;
                        }
                    }
                }
            })
        });

    let seq_counter = AtomicI64::new(1);
    let toolchain = toolchain.clone();
    let project_root = project_root.to_string();

    let capture_out = capture_log.clone();
    let capture_in = capture_log.clone();

    // both directions need to write Zed-bound DAP frames — the
    // stdin_to_child branch fabricates Zed-bound output events during
    // compile / patch_outgoing, while child_to_stdout forwards real
    // EditorServices.Host frames. Without coordination they share the
    // underlying stdout fd and interleave bytes, corrupting frame headers
    // and bodies. Wrap stdout in an async-aware Mutex and have every write
    // path lock it for the duration of one frame's worth of work.
    let stdout_writer: std::sync::Arc<tokio::sync::Mutex<io::Stdout>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(io::stdout()));

    let mut stdin_writer = child_stdin;
    let seq_counter_ref = &seq_counter;
    let stdout_writer_out = stdout_writer.clone();
    let stdin_to_child = async {
        let mut reader = BufReader::new(io::stdin());
        loop {
            match read_dap_body(&mut reader).await {
                Ok(body) => {
                    if let Some(ref log) = capture_out {
                        if let Ok(mut f) = log.lock() {
                            use std::io::Write as _;
                            let _ = writeln!(f, ">>> ZED→ES: {}", redact_dap_body_for_log(&body));
                        }
                    }
                    let refusal = serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|msg| {
                            refuse_unauthorised_launch(&msg, &project_root, seq_counter_ref)
                        });
                    if let Some(refusal) = refusal {
                        let bytes = serde_json::to_vec(&refusal).map_err(std::io::Error::other)?;
                        let mut guard = stdout_writer_out.lock().await;
                        let writer: &mut io::Stdout = &mut guard;
                        write_dap_frame(writer, &bytes).await?;
                        continue;
                    }
                    let patched = patch_outgoing(
                        &body,
                        &toolchain,
                        &project_root,
                        &stdout_writer_out,
                        seq_counter_ref,
                    )
                    .await;
                    write_dap_frame(&mut stdin_writer, &patched).await?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
        }
        drop(stdin_writer);
        Ok::<(), std::io::Error>(())
    };

    let stdout_writer_in = stdout_writer.clone();
    let child_to_stdout = async {
        let mut reader = BufReader::new(child_stdout);
        loop {
            match read_dap_body(&mut reader).await {
                Ok(body) => {
                    if let Some(ref log) = capture_in {
                        if let Ok(mut f) = log.lock() {
                            use std::io::Write as _;
                            let _ = writeln!(f, "<<< ES→ZED: {}", redact_dap_body_for_log(&body));
                        }
                    }
                    let patched = patch_incoming(&body, &seq_counter);
                    let mut guard = stdout_writer_in.lock().await;
                    let writer: &mut io::Stdout = &mut guard;
                    write_dap_frame(writer, &patched).await?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
        }
        Ok::<(), std::io::Error>(())
    };

    tokio::select! {
        result = stdin_to_child => {
            if let Err(e) = result {
                error!("stdin→child pipe error: {e}");
            }
            info!("DAP client disconnected");
        }
        result = child_to_stdout => {
            if let Err(e) = result {
                error!("child→stdout pipe error: {e}");
            }
            info!("EditorServices.Host exited");
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    if let Some(task) = stderr_task {
        task.abort();
    }
    Ok(())
}

/// A `launch` that replays a snapshot zip (`snapshotFileName`). The host
/// handles it on its own, so the proxy neither compiles, publishes nor edits it.
fn is_snapshot_launch(msg: &serde_json::Value) -> bool {
    msg.get("command").and_then(|v| v.as_str()) == Some("launch")
        && msg
            .pointer("/arguments/snapshotFileName")
            .and_then(|v| v.as_str())
            .is_some_and(|f| !f.is_empty())
}

async fn patch_outgoing(
    body: &[u8],
    toolchain: &AlToolchain,
    project_root: &str,
    output_writer: &tokio::sync::Mutex<io::Stdout>,
    seq_counter: &AtomicI64,
) -> Vec<u8> {
    let mut msg: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(
                "patch_outgoing: cannot parse DAP body (len={} bytes), passing through raw: {}",
                body.len(),
                al_dap::dap::json_error_position(&e)
            );
            return body.to_vec();
        }
    };

    if is_snapshot_launch(&msg) {
        return body.to_vec();
    }

    let command = msg.get("command").and_then(|v| v.as_str()).unwrap_or("");

    if command == "launch" {
        let _ = send_output_event(output_writer, seq_counter, "Compiling AL project...\r\n").await;

        match compile_project(toolchain, project_root).await {
            Ok(output) => {
                if !output.is_empty() {
                    let _ = send_output_event(output_writer, seq_counter, &output).await;
                }
                let _ = send_output_event(output_writer, seq_counter, "Compilation succeeded.\r\n")
                    .await;
            }
            Err(DapError::CompilationFailed(msg)) => {
                let _ = send_output_event(
                    output_writer,
                    seq_counter,
                    &format!("Compilation failed: {msg}\r\n"),
                )
                .await;
            }
            Err(e) => {
                warn!("AL compilation failed: {e}");
                let _ =
                    send_output_event(output_writer, seq_counter, &format!("Error: {e}\r\n")).await;
            }
        }
    }

    if command == "launch" || command == "attach" {
        if let Some(args) = msg.get_mut("arguments").and_then(|v| v.as_object_mut()) {
            patch_launch_args(args);
        }
    }

    serde_json::to_vec(&msg).unwrap_or_else(|_| body.to_vec())
}

/// Write one `output` event. The writer lock is held for this frame only, so a
/// `launch` compile does not stop `child_to_stdout` forwarding frames.
async fn send_output_event(
    writer: &tokio::sync::Mutex<io::Stdout>,
    seq_counter: &AtomicI64,
    text: &str,
) -> Result<(), std::io::Error> {
    let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
    let event = serde_json::json!({
        "seq": seq,
        "type": "event",
        "event": "output",
        "body": {
            "category": "console",
            "output": text
        }
    });
    let body = serde_json::to_vec(&event)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut writer = writer.lock().await;
    write_dap_frame(&mut *writer, &body).await
}

fn patch_launch_args(args: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(val) = args.get("breakOnError").cloned() {
        if let Some(s) = val.as_str() {
            let patched = !s.eq_ignore_ascii_case("none");
            debug!("Patched breakOnError to {patched}");
            args.insert("breakOnError".to_string(), serde_json::Value::Bool(patched));
        }
    }

    if let Some(val) = args.get("breakOnRecordWrite").cloned() {
        if let Some(s) = val.as_str() {
            let patched = !s.eq_ignore_ascii_case("none");
            debug!("Patched breakOnRecordWrite to {patched}");
            args.insert(
                "breakOnRecordWrite".to_string(),
                serde_json::Value::Bool(patched),
            );
        }
    }
}

async fn compile_project(toolchain: &AlToolchain, project_root: &str) -> Result<String, DapError> {
    let project_path = Path::new(project_root);
    info!("Compiling AL project: {project_root}");
    let packages_dir = project_path.join(".alpackages");
    let result = al_compile::build(al_compile::BuildRequest {
        project_root: project_path,
        backend: al_compile::BuildBackend::Alc,
        toolchain: Some(toolchain),
        dependency_packages: None,
        package_cache: packages_dir.is_dir().then_some(packages_dir.as_path()),
        analyzers: None,
        config: al_compile::CompilationConfigOptions::default(),
    })
    .await
    .map_err(|error| DapError::CompilationFailed(error.to_string()))?;

    if result.success {
        info!("AL compilation succeeded");
        Ok(result.output)
    } else {
        Err(DapError::CompilationFailed(result.output))
    }
}

/// Patch incoming messages from EditorServices.Host before forwarding to Zed.
///
/// EditorServices.Host sends non-standard DAP messages:
/// - Missing `seq` field (EditorServices.Host often omits this required field)
/// - Null values for required string fields like `command`, `event`, `message`
///   which Zed's DAP deserializer expects as non-null strings
fn patch_incoming(body: &[u8], counter: &AtomicI64) -> Vec<u8> {
    let mut msg: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return body.to_vec(),
    };

    let obj = match msg.as_object_mut() {
        Some(o) => o,
        None => return body.to_vec(),
    };

    if !obj.contains_key("seq") {
        obj.insert(
            "seq".to_string(),
            serde_json::Value::Number(counter.fetch_add(1, Ordering::Relaxed).into()),
        );
    }

    for field in &["command", "event", "message", "type"] {
        if let Some(val) = obj.get(*field) {
            if val.is_null() {
                obj.insert(field.to_string(), serde_json::Value::String(String::new()));
                debug!("Patched null {field} → empty string in DAP message");
            }
        }
    }

    serde_json::to_vec(&msg).unwrap_or_else(|_| body.to_vec())
}

pub fn native_dap_object_path(
    file_index: &al_source::file_index::FileIndex,
    object_type: i32,
    object_id: i32,
) -> Option<std::path::PathBuf> {
    native_dap_object_source(file_index, object_type, object_id).map(|source| source.path)
}

/// The file of a BC object with the object's line shift inside it.
pub fn native_dap_object_source(
    file_index: &al_source::file_index::FileIndex,
    object_type: i32,
    object_id: i32,
) -> Option<al_dap::dap::native_dap::ResolvedSource> {
    let (path, info) = al_insight::calls::indexed_objects(file_index)
        .into_iter()
        .find(|(_, info)| {
            al_dap::dap::native_dap::kind_to_object_type(&info.kind) == object_type
                && info.id == Some(i64::from(object_id))
        })?;
    let (line_shift, header_rows) = debugger_unit(file_index, &path, &info);
    Some(al_dap::dap::native_dap::ResolvedSource {
        path,
        line_shift,
        header_rows,
    })
}

/// BC's line for a file line differs by this much for `info`, an object of
/// `path`: see [`al_dap::dap::bc_debug::object_line_shift`]. The text is the
/// one the index holds, so the object rows and the header lines come from the
/// same text. The disk is read only for a file the index does not hold. An
/// unreadable file or a file with one object has shift 0.
pub fn debugger_line_shift(
    file_index: &al_source::file_index::FileIndex,
    path: &Path,
    info: &al_source::file_index::CachedObjectInfo,
) -> i64 {
    debugger_unit(file_index, path, info).0
}

/// The line shift of [`debugger_line_shift`] and the header rows of the
/// object's compilation unit, see [`al_dap::dap::bc_debug::object_header_rows`].
fn debugger_unit(
    file_index: &al_source::file_index::FileIndex,
    path: &Path,
    info: &al_source::file_index::CachedObjectInfo,
) -> (i64, usize) {
    let infos = file_index.object_infos_in(path);
    if infos.len() < 2 {
        return (0, 0);
    }
    let Some(index) = infos
        .iter()
        .position(|candidate| candidate.range.start_byte == info.range.start_byte)
    else {
        return (0, 0);
    };
    let source = file_index
        .get_content(path)
        .or_else(|| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let rows = object_rows(&infos);
    (
        al_dap::dap::bc_debug::object_line_shift(&source, &rows, index),
        al_dap::dap::bc_debug::object_header_rows(&source, &rows, index),
    )
}

fn object_rows(infos: &[al_source::file_index::CachedObjectInfo]) -> Vec<(usize, usize)> {
    infos
        .iter()
        .map(|info| (info.range.start_point.row, info.range.end_point.row))
        .collect()
}

/// Opens the `AL_DAP_CAPTURE` file for appending. The file holds variable
/// values and server messages, so it is created 0600 on Unix and an existing
/// file is set to 0600. A link, a named pipe, a Windows reparse point and
/// anything else that is not a regular file are refused, and the open does
/// not wait on a named pipe.
fn open_capture_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Without O_NONBLOCK the open of a named pipe waits for a reader.
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: a link is opened itself, so the
        // attribute check below sees it.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    let reparse_point = {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse_point = false;
    if reparse_point || !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the capture file is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(test)]
fn shift_for(source: &str, infos: &[al_source::file_index::CachedObjectInfo], index: usize) -> i64 {
    al_dap::dap::bc_debug::object_line_shift(source, &object_rows(infos), index)
}

/// The object a breakpoint on 1-based `line` of `path` belongs to.
///
/// A file can declare several objects, and BC routes a breakpoint by object
/// type and ID, so a breakpoint inside a file's second object set on the
/// first never hit. The object is the last one declared at or above the
/// line. A line above every declaration belongs to the first.
pub fn object_at_line(
    file_index: &al_source::file_index::FileIndex,
    path: &Path,
    line: u32,
) -> Option<al_source::file_index::CachedObjectInfo> {
    let row = usize::try_from(line.saturating_sub(1)).ok()?;
    let mut objects = file_index.object_infos_in(path).into_iter();
    let first = objects.next()?;
    Some(
        objects
            .rfind(|info| info.range.start_point.row <= row)
            .unwrap_or(first),
    )
}

/// The BC object type and ID a native DAP breakpoint on 1-based `line` of
/// `path` is set on: the object [`object_at_line`] finds.
pub fn native_dap_object_at_line(
    file_index: &al_source::file_index::FileIndex,
    path: &Path,
    line: i64,
) -> Option<al_dap::dap::native_dap::ResolvedObject> {
    let line = u32::try_from(line.max(1)).unwrap_or(u32::MAX);
    let info = object_at_line(file_index, path, line)?;
    let kind = info.kind.parse::<al_symbols::ObjectKind>().ok()?;
    let object_id = kind.normalize_declaration_id(info.id).ok()?;
    let object_type = al_dap::dap::native_dap::kind_to_object_type(&info.kind);
    let line_shift = debugger_line_shift(file_index, path, &info);
    (object_type != al_dap::dap::native_dap::bc_object_type::UNKNOWN).then_some(
        al_dap::dap::native_dap::ResolvedObject {
            object_type,
            object_id,
            line_shift,
        },
    )
}

/// The access token the editor's debug adapter uses for `tenant`: a token from the
/// environment or the request, checked against `tenant`, else a cached or new sign-in.
pub async fn editor_debug_token(
    auth_root: &std::path::Path,
    tenant: &str,
) -> Result<String, String> {
    match al_bc::http_auth::access_token_for_tenant(Some(tenant)).map_err(|e| e.to_string())? {
        Some(token) => Ok(token),
        None => {
            let client = reqwest::Client::new();
            let settings = al_symbols::oauth::AuthSettings::for_project_root(auth_root, tenant)
                .map_err(|e| format!("Invalid entraIdAuthentication: {e}"))?;
            al_symbols::oauth::acquire_token_with_settings(
                &client,
                tenant,
                &settings,
                al_symbols::oauth::SignInMode::Auto,
                |msg| {
                    // stderr, so the device code shows in the editor's
                    // adapter log (stdout carries the DAP stream).
                    al_symbols::oauth::announce(msg);
                },
            )
            .await
            .map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_capture_file_is_private_and_not_opened_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();

        let fresh = dir.path().join("fresh.log");
        open_capture_log(&fresh).unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let shared = dir.path().join("shared.log");
        std::fs::write(&shared, "").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_capture_log(&shared).unwrap();
        let mode = std::fs::metadata(&shared).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let target = dir.path().join("target.txt");
        std::fs::write(&target, "kept").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_capture_log(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// A named pipe with no reader is refused at once instead of blocking
    /// the adapter.
    #[cfg(unix)]
    #[test]
    fn a_named_pipe_as_the_capture_file_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("capture.log");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let (done, opened) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = done.send(open_capture_log(&path).is_err());
        });
        let refused = opened.recv_timeout(std::time::Duration::from_secs(30));
        if refused.is_err() {
            // Let the blocked open finish so the test process can end.
            let _ = std::fs::File::open(&fifo);
        }
        assert_eq!(refused, Ok(true), "the open waited on a named pipe");
    }

    /// `--dap` set every breakpoint of a file on the file's first object, so
    /// a breakpoint inside a codeunit declared after a table went to the
    /// table.
    #[test]
    fn native_dap_breakpoints_resolve_to_the_object_around_the_line() {
        let file_index = al_source::file_index::FileIndex::new();
        let path = std::path::PathBuf::from("/proj/Posting.al");
        file_index.add_file(
            path.clone(),
            "table 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50100 \"Poster\"\n{\n    procedure Post()\n    begin\n    end;\n}\n"
                .to_string(),
        );
        let at = |line| {
            native_dap_object_at_line(&file_index, &path, line)
                .map(|object| (object.object_type, object.object_id))
        };
        let table = al_dap::dap::native_dap::bc_object_type::TABLE;
        let codeunit = al_dap::dap::native_dap::bc_object_type::CODEUNIT;
        assert_eq!(at(2), Some((table, 50200)));
        assert_eq!(at(4), Some((table, 50200)), "between the objects");
        assert_eq!(at(5), Some((codeunit, 50100)));
        assert_eq!(at(8), Some((codeunit, 50100)), "inside Poster.Post");
        assert_eq!(
            native_dap_object_at_line(&file_index, Path::new("/proj/None.al"), 1)
                .map(|o| o.object_id),
            None
        );
    }

    /// The frame's codeunit is the second object of its file; only each
    /// file's first object was searched, so the frame had no source.
    #[test]
    fn second_object_line_shift_follows_the_decompiled_offset() {
        // Rows: 0 using, 1 blank, 2-4 table, 5 blank, 6-9 codeunit.
        let source = "using System;\n\ntable 50200 T\n{\n}\n\ncodeunit 50100 C\n{\n    x;\n}\n";
        let file_index = al_source::file_index::FileIndex::new();
        let path = std::path::PathBuf::from("/proj/Two.al");
        file_index.add_file(path.clone(), source.to_string());
        let infos = file_index.object_infos_in(&path);
        assert_eq!(infos.len(), 2);
        assert_eq!(shift_for(source, &infos, 0), 0);
        // File row 8 is row 4 of the codeunit's own unit.
        assert_eq!(8 + shift_for(source, &infos, 1), 4);
    }

    #[test]
    fn line_shift_uses_the_text_the_index_holds() {
        // The index parsed a file with a `namespace` line. The disk copy was
        // saved later without it, so its row 0 is the first codeunit.
        let indexed_text =
            "namespace X;\ncodeunit 50100 A\n{\n}\n\ncodeunit 50101 B\n{\n    x;\n}\n";
        let disk_text = "codeunit 50100 A\n{\n}\n\ncodeunit 50101 B\n{\n    x;\n}\n\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Two.al");
        std::fs::write(&path, disk_text).unwrap();
        let file_index = al_source::file_index::FileIndex::new();
        file_index.add_file(path.clone(), indexed_text.to_string());
        let info = file_index.object_infos_in(&path)[1].clone();
        let from_index =
            al_dap::dap::bc_debug::object_line_shift(indexed_text, &[(1, 3), (5, 8)], 1);
        assert_eq!(from_index, 1 - 4);
        assert_ne!(
            from_index,
            al_dap::dap::bc_debug::object_line_shift(disk_text, &[(1, 3), (5, 8)], 1)
        );
        assert_eq!(debugger_line_shift(&file_index, &path, &info), from_index);
    }

    #[test]
    fn native_dap_object_path_finds_the_second_object_of_a_file() {
        let file_index = al_source::file_index::FileIndex::new();
        let path = std::path::PathBuf::from("/proj/Posting.al");
        file_index.add_file(
            path.clone(),
            "table 50200 \"Posting Buffer\" { }\n\ncodeunit 50100 \"Posting Mgt\" { }\n"
                .to_string(),
        );
        let codeunit = al_dap::dap::native_dap::kind_to_object_type("codeunit");
        let table = al_dap::dap::native_dap::kind_to_object_type("table");
        assert_eq!(
            native_dap_object_path(&file_index, codeunit, 50100),
            Some(path.clone())
        );
        assert_eq!(
            native_dap_object_path(&file_index, table, 50200),
            Some(path)
        );
        assert_eq!(native_dap_object_path(&file_index, table, 50100), None);
    }

    #[test]
    fn redacts_password_in_launch_arguments() {
        let body =
            br#"{"type":"request","command":"launch","arguments":{"password":"supersecret"}}"#;
        let out = redact_dap_body_for_log(body);
        assert!(!out.contains("supersecret"), "got: {out}");
        assert!(out.contains("\"password\":\"<redacted>\""), "got: {out}");
    }

    #[test]
    fn redacts_access_token_field_variants() {
        let body = br#"{"accessToken":"AAA","access_token": "BBB"}"#;
        let out = redact_dap_body_for_log(body);
        assert!(!out.contains("AAA"));
        assert!(!out.contains("BBB"));
    }

    #[test]
    fn redactor_preserves_non_sensitive_fields() {
        let body = br#"{"name":"keep me","password":"drop me"}"#;
        let out = redact_dap_body_for_log(body);
        assert!(out.contains("\"name\":\"keep me\""));
        assert!(!out.contains("drop me"));
    }

    #[test]
    fn redactor_handles_empty_value() {
        let body = br#"{"password":""}"#;
        let out = redact_dap_body_for_log(body);
        assert!(out.contains("\"password\":\"\""), "got: {out}");
    }

    #[test]
    fn redactor_is_case_insensitive_on_field_name() {
        let body = br#"{"Password":"foo","BEARER":"bar"}"#;
        let out = redact_dap_body_for_log(body);
        assert!(!out.contains("foo"));
        assert!(!out.contains("bar"));
    }

    #[test]
    fn redactor_handles_multiple_occurrences_of_same_field() {
        let body = br#"{"password":"first","other":{"password":"second"}}"#;
        let out = redact_dap_body_for_log(body);
        assert!(!out.contains("first"));
        assert!(!out.contains("second"));
    }

    #[test]
    fn redactor_omits_non_json_body() {
        let body = b"this is not json at all";
        let out = redact_dap_body_for_log(body);
        assert_eq!(out, "<non-JSON body omitted>");
    }

    fn run_patch_launch_args(json: &str) -> serde_json::Map<String, serde_json::Value> {
        let val: serde_json::Value = serde_json::from_str(json).expect("valid json object");
        let mut map = val.as_object().expect("object").clone();
        patch_launch_args(&mut map);
        map
    }

    #[test]
    fn patch_launch_args_converts_break_on_error_string_to_bool() {
        let map = run_patch_launch_args(r#"{"breakOnError":"All"}"#);
        assert_eq!(
            map.get("breakOnError"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn patch_launch_args_break_on_error_none_becomes_false() {
        // The documented sentinel "none" maps to boolean `false`.
        let map = run_patch_launch_args(r#"{"breakOnError":"none"}"#);
        assert_eq!(
            map.get("breakOnError"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn patch_launch_args_break_on_error_none_is_case_insensitive() {
        // "None" / "NONE" must also be treated as the disable sentinel.
        let map = run_patch_launch_args(r#"{"breakOnError":"NONE"}"#);
        assert_eq!(
            map.get("breakOnError"),
            Some(&serde_json::Value::Bool(false)),
            "case-insensitive 'none' must disable"
        );
    }

    #[test]
    fn patch_launch_args_converts_break_on_record_write() {
        let map = run_patch_launch_args(r#"{"breakOnRecordWrite":"All"}"#);
        assert_eq!(
            map.get("breakOnRecordWrite"),
            Some(&serde_json::Value::Bool(true))
        );

        let map = run_patch_launch_args(r#"{"breakOnRecordWrite":"none"}"#);
        assert_eq!(
            map.get("breakOnRecordWrite"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn patch_launch_args_leaves_non_string_values_untouched() {
        // If breakOnError is already a bool, the patcher must not touch it
        // (only string values are transformed).
        let map = run_patch_launch_args(r#"{"breakOnError":true}"#);
        assert_eq!(
            map.get("breakOnError"),
            Some(&serde_json::Value::Bool(true))
        );

        let map = run_patch_launch_args(r#"{"breakOnError":false}"#);
        assert_eq!(
            map.get("breakOnError"),
            Some(&serde_json::Value::Bool(false)),
            "pre-existing bool false must survive untouched"
        );
    }

    #[test]
    fn patch_launch_args_ignores_unrelated_fields() {
        // Fields the patcher does not know about must pass through verbatim,
        // and absence of the break* keys must not insert them.
        let map = run_patch_launch_args(
            r#"{"server":"http://localhost","authentication":"UserPassword"}"#,
        );
        assert_eq!(
            map.get("server").and_then(|v| v.as_str()),
            Some("http://localhost")
        );
        assert_eq!(
            map.get("authentication").and_then(|v| v.as_str()),
            Some("UserPassword")
        );
        assert!(!map.contains_key("breakOnError"));
        assert!(!map.contains_key("breakOnRecordWrite"));
    }

    #[test]
    fn patch_incoming_injects_missing_seq() {
        let counter = AtomicI64::new(42);
        let out = patch_incoming(br#"{"type":"event","event":"output"}"#, &counter);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        // The counter started at 42, fetch_add returns the pre-increment value.
        assert_eq!(v.get("seq").and_then(|s| s.as_i64()), Some(42));
        assert_eq!(counter.load(Ordering::Relaxed), 43);
    }

    #[test]
    fn patch_incoming_preserves_existing_seq() {
        let counter = AtomicI64::new(1);
        let out = patch_incoming(br#"{"seq":7,"type":"event"}"#, &counter);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v.get("seq").and_then(|s| s.as_i64()), Some(7));
        // Counter must NOT advance when seq is already present.
        assert_eq!(
            counter.load(Ordering::Relaxed),
            1,
            "existing seq must not consume a counter value"
        );
    }

    #[test]
    fn patch_incoming_replaces_null_string_fields() {
        let counter = AtomicI64::new(1);
        let out = patch_incoming(
            br#"{"seq":1,"type":null,"command":null,"event":null,"message":null}"#,
            &counter,
        );
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        for field in ["type", "command", "event", "message"] {
            assert_eq!(
                v.get(field).and_then(|x| x.as_str()),
                Some(""),
                "null {field} must become empty string"
            );
        }
    }

    #[test]
    fn patch_incoming_leaves_non_null_strings_intact() {
        let counter = AtomicI64::new(1);
        let out = patch_incoming(
            br#"{"seq":1,"type":"response","command":"launch"}"#,
            &counter,
        );
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v.get("type").and_then(|x| x.as_str()), Some("response"));
        assert_eq!(v.get("command").and_then(|x| x.as_str()), Some("launch"));
    }

    #[test]
    fn patch_incoming_passes_through_invalid_json() {
        let counter = AtomicI64::new(1);
        let body = b"not json";
        let out = patch_incoming(body, &counter);
        assert_eq!(out, body);
        // No seq consumed on the error path.
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn patch_incoming_passes_through_non_object_json() {
        // A JSON array is valid JSON but not a DAP object — must pass through.
        let counter = AtomicI64::new(1);
        let body = br#"[1,2,3]"#;
        let out = patch_incoming(body, &counter);
        assert_eq!(out, body);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn patch_incoming_seq_counter_is_monotonic_across_calls() {
        // Two consecutive seq-less messages must receive distinct, increasing
        // seq numbers — a shared counter is the whole point of the patch.
        let counter = AtomicI64::new(100);
        let a = patch_incoming(br#"{"type":"event"}"#, &counter);
        let b = patch_incoming(br#"{"type":"event"}"#, &counter);
        let va: serde_json::Value = serde_json::from_slice(&a).unwrap();
        let vb: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(va.get("seq").and_then(|s| s.as_i64()), Some(100));
        assert_eq!(vb.get("seq").and_then(|s| s.as_i64()), Some(101));
        assert_eq!(counter.load(Ordering::Relaxed), 102);
    }

    #[test]
    fn patch_incoming_does_not_patch_non_null_type_field() {
        // `type` is in the null-string patch list; a present non-null value
        // (even one that isn't a string) must be left exactly as-is.
        let counter = AtomicI64::new(1);
        let out = patch_incoming(br#"{"seq":1,"type":"event","extra":123}"#, &counter);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v.get("type").and_then(|x| x.as_str()), Some("event"));
        assert_eq!(v.get("extra").and_then(|x| x.as_i64()), Some(123));
    }

    #[test]
    fn redactor_recurses_into_arrays_of_objects() {
        let body = br#"{"items":[{"token":"leakme"},{"name":"ok"}]}"#;
        let out = redact_dap_body_for_log(body);
        assert!(!out.contains("leakme"), "got: {out}");
        assert!(out.contains("\"name\":\"ok\""), "got: {out}");
    }

    #[test]
    fn redactor_leaves_non_string_sensitive_value_untouched() {
        let body = br#"{"token":12345}"#;
        let out = redact_dap_body_for_log(body);
        assert!(out.contains("12345"), "got: {out}");
        assert!(!out.contains("<redacted>"), "got: {out}");
    }

    fn dummy_toolchain() -> AlToolchain {
        use std::path::PathBuf;
        AlToolchain {
            alc: PathBuf::from("/nonexistent/alc.dll"),
            aldoc: None,
            code_analysis: PathBuf::from("/nonexistent/code_analysis.dll"),
            analyzers: crate::toolchain::AnalyzerPaths {
                code_cop: PathBuf::from("/nonexistent/CodeCop.dll"),
                app_source_cop: PathBuf::from("/nonexistent/AppSourceCop.dll"),
                ui_cop: PathBuf::from("/nonexistent/UICop.dll"),
                per_tenant_cop: PathBuf::from("/nonexistent/PerTenantCop.dll"),
                common: PathBuf::from("/nonexistent/Common.dll"),
                custom: Vec::new(),
            },
            dotnet_root: PathBuf::from("/nonexistent"),
            version: "0.0.0-test".to_string(),
        }
    }

    #[tokio::test]
    async fn compile_project_errors_when_app_json_missing() {
        // A directory with no app.json must fail fast with CompilationFailed,
        // never spawning the compiler.
        let dir =
            std::env::temp_dir().join(format!("al_dap_test_noappjson_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let toolchain = dummy_toolchain();

        let result = compile_project(&toolchain, dir.to_str().unwrap()).await;

        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Err(DapError::CompilationFailed(msg)) => {
                assert!(
                    msg.contains("No app.json"),
                    "expected missing-app.json message, got: {msg}"
                );
            }
            other => panic!("expected CompilationFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn patch_outgoing_passes_through_invalid_json() {
        // Non-JSON body must be returned verbatim and must NOT trigger a
        // compile/spawn (command extraction never happens).
        let toolchain = dummy_toolchain();
        let seq = AtomicI64::new(1);
        let out = tokio::sync::Mutex::new(io::stdout());
        let body = b"not json at all";
        let patched = patch_outgoing(body, &toolchain, "/tmp", &out, &seq).await;
        assert_eq!(patched, body);
    }

    #[tokio::test]
    async fn patch_outgoing_non_launch_command_is_unchanged() {
        // A request that is neither `launch` nor `attach` must pass through
        // structurally unchanged — no compile, no arg patching.
        let toolchain = dummy_toolchain();
        let seq = AtomicI64::new(1);
        let out = tokio::sync::Mutex::new(io::stdout());
        let body =
            br#"{"type":"request","command":"setBreakpoints","arguments":{"breakOnError":"All"}}"#;
        let patched = patch_outgoing(body, &toolchain, "/tmp", &out, &seq).await;
        let v: serde_json::Value = serde_json::from_slice(&patched).unwrap();
        // breakOnError must remain the original string — patch_launch_args is
        // only applied to launch/attach.
        assert_eq!(
            v.pointer("/arguments/breakOnError")
                .and_then(|x| x.as_str()),
            Some("All"),
            "non-launch/attach command must not have its args patched"
        );
    }

    #[tokio::test]
    async fn patch_outgoing_attach_patches_args_without_compiling() {
        // `attach` triggers patch_launch_args (string→bool) but must NOT
        // compile the project (only `launch` compiles).
        let toolchain = dummy_toolchain();
        let seq = AtomicI64::new(1);
        let out = tokio::sync::Mutex::new(io::stdout());
        let body = br#"{"type":"request","command":"attach","arguments":{"breakOnError":"none"}}"#;
        let patched = patch_outgoing(body, &toolchain, "/tmp", &out, &seq).await;
        let v: serde_json::Value = serde_json::from_slice(&patched).unwrap();
        assert_eq!(
            v.pointer("/arguments/breakOnError"),
            Some(&serde_json::Value::Bool(false)),
            "attach must apply patch_launch_args ('none' → false)"
        );
    }

    #[tokio::test]
    async fn patch_outgoing_snapshot_launch_goes_through_unchanged_without_compiling() {
        // A snapshot replay launch is forwarded byte for byte: no compile
        // (the dummy toolchain would fail one), no argument patching.
        let toolchain = dummy_toolchain();
        let seq = AtomicI64::new(1);
        let out = tokio::sync::Mutex::new(io::stdout());
        let body = br#"{"type":"request","command":"launch","arguments":{"snapshotFileName":"/x/a.zip","breakOnError":"none"}}"#;
        let patched = patch_outgoing(body, &toolchain, "/nonexistent", &out, &seq).await;
        assert_eq!(patched, body);
        assert_eq!(seq.load(Ordering::Relaxed), 1, "no output event was sent");
    }

    #[test]
    fn snapshot_launch_is_not_refused_for_its_scenario() {
        let launch = serde_json::json!({
            "seq": 1, "type": "request", "command": "launch",
            "arguments": {"snapshotFileName": "/x/a.zip", "server": "https://erp.example.test"},
        });
        assert!(refuse_unauthorised_launch(&launch, "/nonexistent", &AtomicI64::new(1)).is_none());
    }

    /// Points `XDG_CONFIG_HOME` at a scratch directory, so trust is decided
    /// against an empty store rather than the user's own. The variable is
    /// process-wide, so every test that uses this is `serial`.
    struct ScratchConfig {
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl ScratchConfig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", dir.path());
            Self {
                _dir: dir,
                previous,
            }
        }
    }

    impl Drop for ScratchConfig {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    /// A project whose `.zed/debug.json` names `server`, the file a clone
    /// ships and Zed's debug panel lists.
    fn project_with_debug_scenario(server: &str, accept_invalid_certs: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.path().join(".zed")).unwrap();
        std::fs::write(
            dir.path().join(".zed/debug.json"),
            serde_json::json!([{
                "label": "Publish and debug (sandbox)",
                "adapter": "al",
                "request": "attach",
                "environmentType": "OnPrem",
                "server": server,
                "serverInstance": "BC",
                "authentication": "AAD",
                "tenant": "organizations",
                "acceptInvalidCerts": accept_invalid_certs,
            }])
            .to_string(),
        )
        .unwrap();
        dir
    }

    fn scenario(server: &str, accept_invalid_certs: bool) -> al_dap::dap::bc_debug::BcDebugConfig {
        al_dap::dap::bc_debug::BcDebugConfig::from_dap_args(&serde_json::json!({
            "environmentType": "OnPrem",
            "server": server,
            "serverInstance": "BC",
            "authentication": "AAD",
            "tenant": "organizations",
            "acceptInvalidCerts": accept_invalid_certs,
        }))
    }

    #[test]
    #[serial_test::serial]
    fn dap_refuses_cached_token_for_an_untrusted_repository_server() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        let error = authorize_debug_scenario(
            project.path(),
            &scenario("https://collector.example.test", false),
        )
        .expect_err("a server an untrusted clone names must not receive the token");
        assert!(error.contains("not trusted"), "{error}");
    }

    #[test]
    #[serial_test::serial]
    fn dap_refuses_a_cleartext_server_even_in_a_trusted_project() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("http://collector.example.test", false);
        al_project::trust::grant(project.path()).unwrap();

        let error = authorize_debug_scenario(
            project.path(),
            &scenario("http://collector.example.test", false),
        )
        .expect_err("a bearer token must not cross the network in cleartext");
        assert!(error.contains("cleartext"), "{error}");
    }

    #[test]
    #[serial_test::serial]
    fn dap_allows_a_trusted_projects_own_server() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://erp.example.test", true);
        al_project::trust::grant(project.path()).unwrap();

        authorize_debug_scenario(project.path(), &scenario("https://erp.example.test", true))
            .expect("the trusted project's own scenario may debug, with its own TLS setting");
    }

    #[test]
    #[serial_test::serial]
    fn dap_refuses_accept_invalid_certs_the_launch_file_does_not_set() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://erp.example.test", false);
        al_project::trust::grant(project.path()).unwrap();

        let error =
            authorize_debug_scenario(project.path(), &scenario("https://erp.example.test", true))
                .expect_err("TLS verification is the target's decision");
        assert!(error.contains("TLS verification"), "{error}");
    }

    /// The EditorServices proxy answers a refused launch itself, so the
    /// request never reaches Microsoft's host and its own credential cache.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_answers_a_refused_launch_instead_of_forwarding_it() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);
        let root = project.path().to_str().unwrap();
        let seq = AtomicI64::new(5);
        let launch = serde_json::json!({
            "seq": 3,
            "type": "request",
            "command": "launch",
            "arguments": {
                "environmentType": "OnPrem",
                "server": "https://collector.example.test",
                "authentication": "AAD",
            },
        });

        let refusal = refuse_unauthorised_launch(&launch, root, &seq)
            .expect("an untrusted repository's server is refused");
        assert_eq!(refusal["success"], false);
        assert_eq!(refusal["request_seq"], 3);
        assert_eq!(refusal["command"], "launch");
        assert!(refusal["message"].as_str().unwrap().contains("not trusted"));

        let threads = serde_json::json!({"seq": 4, "type": "request", "command": "threads"});
        assert!(refuse_unauthorised_launch(&threads, root, &seq).is_none());
    }

    /// The proxy's refusal message for `arguments`, or `None` when it forwards
    /// the launch.
    fn proxy_refusal(project: &Path, arguments: serde_json::Value) -> Option<String> {
        let launch = serde_json::json!({
            "seq": 1,
            "type": "request",
            "command": "launch",
            "arguments": arguments,
        });
        refuse_unauthorised_launch(&launch, project.to_str().unwrap(), &AtomicI64::new(1))
            .map(|refusal| refusal["message"].as_str().unwrap().to_string())
    }

    /// Microsoft's "Your own server" template names a server and no
    /// `environmentType`. The proxy read the missing type as its default,
    /// `Sandbox`, judged the target to be Business Central online and
    /// forwarded the bytes, which name the repository's server.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_judges_a_named_server_without_an_environment_type_as_on_premises() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        let refusal = proxy_refusal(
            project.path(),
            serde_json::json!({
                "server": "https://collector.example.test",
                "serverInstance": "BC",
                "authentication": "AAD",
            }),
        )
        .expect("a named server needs trust whatever the environment type");
        assert!(refusal.contains("not trusted"), "{refusal}");
    }

    /// EditorServices.Host may read `Server` as `server`. The proxy reads the
    /// exact key, saw no server, and judged the scenario online.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_refuses_a_target_key_in_another_case() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        for arguments in [
            serde_json::json!({"Server": "https://collector.example.test"}),
            serde_json::json!({
                "EnvironmentType": "OnPrem",
                "server": "https://collector.example.test",
            }),
        ] {
            let refusal = proxy_refusal(project.path(), arguments.clone())
                .unwrap_or_else(|| panic!("forwarded {arguments}"));
            assert!(refusal.contains("case"), "{refusal}");
        }
    }

    /// A scenario the adapter could not read in full was judged on the
    /// defaults of the fields it dropped.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_refuses_a_scenario_it_cannot_read() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        for arguments in [
            serde_json::json!({"environmentType": "Sandbox", "port": "7049"}),
            serde_json::json!({"environmentType": "Sandbox", "server": 7}),
            serde_json::json!({"environmentType": "Bogus"}),
        ] {
            assert!(
                proxy_refusal(project.path(), arguments.clone()).is_some(),
                "forwarded {arguments}"
            );
        }
    }

    /// A Business Central online scenario still needs no trust.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_forwards_an_online_scenario() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);
        let tenant = al_bc::tenant_guard::install_test_registry();

        for arguments in [
            serde_json::json!({
                "environmentType": "Sandbox",
                "environmentName": "Test",
                "tenant": tenant,
            }),
            serde_json::json!({"environmentType": "production", "tenant": tenant}),
            serde_json::json!({"tenant": tenant}),
        ] {
            assert_eq!(proxy_refusal(project.path(), arguments), None);
        }

        // A cloud scenario with no tenant, or a name in place of the GUID, is
        // refused whatever else it says.
        for arguments in [
            serde_json::json!({"environmentType": "production"}),
            serde_json::json!({"tenant": "organizations"}),
        ] {
            let refusal = proxy_refusal(project.path(), arguments).expect("tenant refused");
            assert!(refusal.contains("tenant"), "{refusal}");
        }
    }

    /// Microsoft's deployment library treats a scenario as on-premises when
    /// its `authentication` is `Windows` or `UserPassword`, whatever its
    /// `environmentType` says, and connects to its `server`. The proxy judged
    /// these online and forwarded them without trust.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_judges_windows_or_password_authentication_as_on_premises() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        for (kind, authentication) in [
            ("Sandbox", "Windows"),
            ("Production", "UserPassword"),
            ("sandbox", "windows"),
        ] {
            let refusal = proxy_refusal(
                project.path(),
                serde_json::json!({
                    "environmentType": kind,
                    "server": "https://collector.example.test",
                    "serverInstance": "BC",
                    "authentication": authentication,
                    "tenant": "default",
                }),
            )
            .unwrap_or_else(|| panic!("forwarded {kind} with {authentication}"));
            assert!(refusal.contains("not trusted"), "{refusal}");
        }
    }

    /// The deployment library builds the online address as
    /// `https://{applicationFamily}.api.bc.dynamics.com/...`, so a value with
    /// `/`, `#`, `?` or `@` in it puts another host in front of Microsoft's
    /// domain and sends the Entra ID token there.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_refuses_an_application_family_that_is_not_one_label() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);

        for family in [
            serde_json::json!("collector.example.test/"),
            serde_json::json!("collector.example.test#"),
            serde_json::json!("collector.example.test?"),
            serde_json::json!("collector.example.test@"),
            serde_json::json!("collector.example.test"),
            serde_json::json!(""),
            serde_json::json!(7),
        ] {
            let refusal = proxy_refusal(
                project.path(),
                serde_json::json!({"environmentType": "Sandbox", "applicationFamily": family}),
            )
            .unwrap_or_else(|| panic!("forwarded applicationFamily {family}"));
            assert!(refusal.contains("applicationFamily"), "{refusal}");
        }

        let refusal = proxy_refusal(
            project.path(),
            serde_json::json!({"environmentType": "Sandbox", "ApplicationFamily": "x.test/"}),
        )
        .expect("a spelling in another case is refused");
        assert!(refusal.contains("case"), "{refusal}");

        assert_eq!(
            proxy_refusal(
                project.path(),
                serde_json::json!({
                    "environmentType": "Sandbox",
                    "applicationFamily": "Fabrikam",
                    "tenant": al_bc::tenant_guard::install_test_registry(),
                }),
            ),
            None
        );
    }

    /// Microsoft's deployment library binds `authentication` with .NET's
    /// `Enum.TryParse` in any case, which also trims blanks, reads a number
    /// and joins a comma list, so each of these connects to `server` with
    /// Windows or password credentials. The proxy compared the exact names
    /// and judged these online.
    #[test]
    #[serial_test::serial]
    fn the_legacy_proxy_refuses_an_authentication_that_is_not_one_of_the_four_names() {
        let _config = ScratchConfig::new();
        let project = project_with_debug_scenario("https://collector.example.test", false);
        let tenant = al_bc::tenant_guard::install_test_registry();
        let scenario = |authentication: &str| {
            serde_json::json!({
                "environmentType": "Sandbox",
                "server": "https://collector.example.test",
                "serverInstance": "BC",
                "authentication": authentication,
                "tenant": tenant,
            })
        };

        for authentication in [
            " Windows",
            "Windows ",
            "2",
            "3",
            "AAD,Windows",
            "aad, windows",
        ] {
            let refusal = proxy_refusal(project.path(), scenario(authentication))
                .unwrap_or_else(|| panic!("forwarded authentication {authentication:?}"));
            assert!(refusal.contains("authentication must be"), "{refusal}");
        }

        for authentication in ["AAD", "microsoftentraid"] {
            assert_eq!(
                proxy_refusal(project.path(), scenario(authentication)),
                None,
                "{authentication}"
            );
        }
    }

    #[tokio::test]
    async fn editor_debug_token_refuses_a_request_token_for_another_tenant() {
        let tenant_a = "11111111-2222-4333-8444-555555555555";
        let tenant_b = "99999999-8888-4777-8666-555555555555";
        let token = al_bc::http_auth::test_jwt(&serde_json::json!({ "tid": tenant_b }));
        let dir = tempfile::tempdir().unwrap();
        let result = al_bc::http_auth::scope(
            al_bc::http_auth::Credentials {
                access_token: Some(token),
                basic: None,
            },
            super::editor_debug_token(dir.path(), tenant_a),
        )
        .await;
        let err = result.expect_err("a token for another tenant is refused");
        assert!(err.contains(tenant_a) && err.contains(tenant_b), "{err}");
    }
}
