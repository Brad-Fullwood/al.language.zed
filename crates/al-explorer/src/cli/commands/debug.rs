//! `al-explorer debug`, `snapshot` and `profile` subcommands: the CLI front
//! for the daemon's debug-session, snapshot and profiling methods.

use std::fmt::Write as _;
use std::process::ExitCode;

use serde_json::Value;

use super::super::{DebugCommands, ProfileCommands, SnapshotCommands};

use super::{
    absolutize_path, command_timeout, connect, connect_local, file_to_uri, print_json,
    report_error, request_checked, set_command_timeout, terminal_lines, terminal_text, text_field,
};

pub fn cmd_debug(subcmd: &DebugCommands, json: bool) -> ExitCode {
    match subcmd {
        DebugCommands::Start { config } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            set_command_timeout(&mut client, std::time::Duration::from_secs(120));
            let mut params = serde_json::json!({ "cmd": "start" });
            if let Some(config) = config {
                params["config"] = serde_json::Value::String(config.clone());
            }
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", debug_start_text(&result));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::Breakpoint {
            file,
            line,
            condition,
        } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let abs_file = match file_to_uri(file) {
                Ok(uri) => uri,
                Err(error) => return report_error(&error, json),
            };
            let mut params = serde_json::json!({
                "cmd": "breakpoint",
                "file": abs_file,
                "line": line,
            });
            if let Some(condition) = condition {
                params["condition"] = serde_json::Value::String(condition.clone());
            }
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        let bps = result.get("breakpoints").and_then(|v| v.as_array());
                        if let Some(bps) = bps {
                            for bp in bps {
                                println!("{}", breakpoint_line(bp));
                            }
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::State => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let params = serde_json::json!({"cmd": "state"});
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", debug_state_text(&result));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::Eval { expr } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let params = serde_json::json!({"cmd": "eval", "expr": expr});
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        println!("{}", debug_eval_line(&result));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::Continue => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let params = serde_json::json!({"cmd": "continue"});
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        let status = text_field(&result, "status", "?");
                        println!("Continued. Status: {status}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::Step { step_type } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let params = serde_json::json!({"cmd": "step", "stepType": step_type});
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", debug_step_text(&result));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::History { var } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let mut params = serde_json::json!({"cmd": "history"});
            if let Some(var) = var {
                params["var"] = serde_json::Value::String(var.clone());
            }
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        let hits = result.get("hits").and_then(|v| v.as_array());
                        if let Some(hits) = hits {
                            if hits.is_empty() {
                                println!("No breakpoint hits recorded.");
                            } else {
                                for hit in hits {
                                    let seq = hit.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                                    let ts = text_field(hit, "timestamp", "?");
                                    println!("Hit #{seq} at {ts}");
                                }
                            }
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }
        DebugCommands::Stop { forget } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let params = stop_params(*forget);
            match request_checked(&mut client, "debug", Some(params)) {
                Ok(result) => {
                    let status = result.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                    let stopped = debug_stop_actually_stopped(status);
                    if stopped {
                        if json {
                            print_json(&result);
                        } else if status == "forgotten" {
                            println!(
                                "Debug session removed. Business Central may keep it until its own timeout."
                            );
                        } else {
                            println!("Debug session stopped.");
                        }
                        ExitCode::SUCCESS
                    } else {
                        if json {
                            print_json(&stop_failure_json(status));
                        } else {
                            eprintln!("{}", stop_failure_line(status));
                        }
                        ExitCode::FAILURE
                    }
                }
                Err(e) => report_error(&e, json),
            }
        }
    }
}

/// The text `debug state` prints: the session, where it stopped and each
/// variable. Names and values come from the BC debugger.
fn debug_state_text(result: &Value) -> String {
    let mut out = String::new();
    let status = text_field(result, "status", "?");
    let session_id = text_field(result, "sessionId", "?");
    let _ = writeln!(out, "Session {session_id}: {status}");
    if let Some(loc) = result.get("location") {
        let file = text_field(loc, "file", "?");
        let line = loc.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let proc = text_field(loc, "procedure", "");
        let _ = writeln!(out, "  at {file}:{line} ({proc})");
    }
    if let Some(vars) = result.get("variables").and_then(|v| v.as_array()) {
        let _ = writeln!(out, "  Variables:");
        for var in vars {
            let name = text_field(var, "name", "?");
            let val = text_field(var, "value", "?");
            let ty = text_field(var, "typeName", "?");
            let _ = writeln!(out, "    {name}: {ty} = {val}");
        }
    }
    out
}

/// The line `debug eval` prints: the value and its type.
fn debug_eval_line(result: &Value) -> String {
    let val = text_field(result, "result", "?");
    let ty = text_field(result, "typeName", "?");
    format!("{val} ({ty})")
}

/// The text `debug step` prints: the status and the new location.
fn debug_step_text(result: &Value) -> String {
    let mut out = String::new();
    let status = text_field(result, "status", "?");
    let _ = writeln!(out, "Stepped. Status: {status}");
    if let Some(loc) = result.get("location") {
        let file = text_field(loc, "file", "?");
        let line = loc.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let _ = writeln!(out, "  at {file}:{line}");
    }
    out
}

/// The table `profile analyze` prints for the profile's hotspots.
fn hotspots_text(spots: &[Value]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:>8}  {:>8}  {:>8}  PROCEDURE",
        "SELF(ms)", "TOTAL(ms)", "HITS"
    );
    let _ = writeln!(out, "{}", "-".repeat(80));
    for h in spots {
        let proc = text_field(h, "procedure", "?");
        let self_ms = h.get("selfTimeMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let total_ms = h.get("totalTimeMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let hits = h.get("hitCount").and_then(|v| v.as_u64()).unwrap_or(0);
        let label = match h.get("object").and_then(|v| v.as_str()) {
            Some(object) => format!("{proc} ({})", terminal_text(object)),
            None => proc,
        };
        let _ = writeln!(out, "{self_ms:>8.1}  {total_ms:>8.1}  {hits:>8}  {label}");
    }
    out
}

/// Whether the analyzed profile gave measured or estimated times. An empty or
/// invalid one fails `profile analyze`.
fn profile_has_times(result: &Value) -> bool {
    matches!(
        result.get("state").and_then(Value::as_str),
        Some("measured" | "estimated")
    )
}

/// What `profile analyze` prints.
fn profile_analysis_text(result: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", text_field(result, "message", "No message."));
    if !profile_has_times(result) {
        return out;
    }
    let duration = result
        .get("durationMs")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let _ = writeln!(out, "Profile duration: {duration:.1}ms\n");
    match result.get("hotspots").and_then(Value::as_array) {
        Some(spots) if !spots.is_empty() => {
            out.push_str(&hotspots_text(spots));
            let _ = writeln!(out, "\n{} hotspot(s) shown", spots.len());
        }
        _ => out.push_str("No hotspots found in profile.\n"),
    }
    out
}

/// Whether a `debug stop` response's `status` field means a session was
/// actually stopped, versus e.g. "no active debug session" — a request the
/// daemon reports as `Ok` (not a JSON-RPC error) even though there was
/// nothing to stop. Per `Docs/reference/cli-commands.md`'s exit contract
/// ("0 means the requested gate passed"), only the former should exit 0.
fn debug_stop_actually_stopped(status: &str) -> bool {
    status == "stopped" || status == "forgotten"
}

/// The request `debug stop` sends to the daemon.
fn stop_params(forget: bool) -> Value {
    serde_json::json!({"cmd": "stop", "forget": forget})
}

/// The stderr line for a `debug stop` answer that did not stop a session.
fn stop_failure_line(status: &str) -> String {
    format!("Debug stop: {}.", terminal_text(status))
}

/// The stdout object for a `debug stop --json` answer that did not stop a
/// session.
fn stop_failure_json(status: &str) -> Value {
    serde_json::json!({"error": stop_failure_line(status), "status": status})
}

/// What `debug start` prints. The session is bound by opening `browserUrl`,
/// so the URL is printed when the daemon returns one.
fn debug_start_text(result: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Debug session started: {} (status: {})",
        text_field(result, "session", "?"),
        text_field(result, "status", "?")
    );
    if let Some(url) = result.get("browserUrl").and_then(Value::as_str) {
        let _ = writeln!(
            out,
            "Open this URL to bind the session: {}",
            terminal_text(url)
        );
    }
    if let Some(context) = result.get("debugContext").and_then(Value::as_str) {
        let _ = writeln!(
            out,
            "To stop in a live test: al-explorer test-run <codeunit ID> --live --debug-context {}",
            terminal_text(context)
        );
    }
    out
}

/// Exit status for `snapshot status` and `profile status`: a failed capture exits 1.
fn status_exit_code(result: &Value) -> ExitCode {
    if result.get("status").and_then(Value::as_str) == Some("Failed") {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn warning_lines(result: &Value) -> String {
    let mut out = String::new();
    for warning in result
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let _ = writeln!(out, "Warning: {}", terminal_text(warning));
    }
    out
}

/// What `snapshot start` prints.
fn snapshot_start_text(result: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Snapshot session started: {} ({})",
        text_field(result, "debuggingContext", "?"),
        text_field(result, "attachKind", "?")
    );
    for point in result
        .get("snappoints")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let line = point.get("line").and_then(Value::as_u64).unwrap_or(0);
        let id = point.get("id").and_then(Value::as_i64).unwrap_or(0);
        let condition = match point.get("condition").and_then(Value::as_str) {
            Some(condition) if !condition.is_empty() => {
                format!(" if {}", terminal_text(condition))
            }
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "  {} {id} line {line}{condition} ({})",
            text_field(point, "objectType", "?"),
            text_field(point, "origin", "?")
        );
    }
    out.push_str(&warning_lines(result));
    out
}

/// What `snapshot status` prints.
fn snapshot_status_text(result: &Value) -> String {
    let seconds = result
        .get("secondsSinceStarted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut out = format!(
        "{}: {} ({seconds}s since started)\n",
        text_field(result, "debuggingContext", "?"),
        text_field(result, "status", "?")
    );
    out.push_str(&warning_lines(result));
    out
}

/// What `snapshot finish` prints.
fn snapshot_finish_text(result: &Value) -> String {
    let mut out = String::new();
    if result.get("empty").and_then(Value::as_bool) == Some(true) {
        let _ = writeln!(out, "{}", text_field(result, "message", "Empty snapshot."));
    } else {
        let bytes = result.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let _ = writeln!(
            out,
            "Snapshot saved: {} ({bytes} bytes)",
            text_field(result, "zipPath", "?")
        );
        if let Some(profile) = result.get("cpuProfilePath").and_then(Value::as_str) {
            let _ = writeln!(out, "CPU profile: {}", terminal_text(profile));
        }
    }
    out.push_str(&warning_lines(result));
    out
}

/// The table `snapshot list` prints for the stored sessions.
fn snapshot_sessions_text(sessions: &[Value]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<38} {:<12} {:<28} {:<10} ZIP",
        "CONTEXT", "STATUS", "ENVIRONMENT", "STARTED"
    );
    for session in sessions {
        let started = session
            .get("createdAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let environment = match session.get("environmentName").and_then(Value::as_str) {
            Some(name) => terminal_text(name),
            None => text_field(session, "environmentType", "?"),
        };
        let _ = writeln!(
            out,
            "{:<38} {:<12} {:<28} {:<10} {}",
            text_field(session, "debuggingContext", "?"),
            text_field(session, "lastStatus", "-"),
            environment,
            started,
            text_field(session, "zipPath", "-")
        );
    }
    out
}

fn snapshot_params(cmd: &str, pairs: Vec<(&str, Option<Value>)>) -> Value {
    let mut params = serde_json::json!({ "cmd": cmd });
    for (key, value) in pairs {
        if let Some(value) = value {
            params[key] = value;
        }
    }
    params
}

/// The daemon `snapshot` request each `snapshot` subcommand sends.
fn snapshot_request(subcmd: &SnapshotCommands) -> Result<Value, String> {
    Ok(match subcmd {
        SnapshotCommands::Start {
            config,
            snap,
            break_on_next,
            user,
            session_id,
            verbosity,
            allow_production,
        } => snapshot_params(
            "start",
            vec![
                ("config", config.as_ref().map(|c| serde_json::json!(c))),
                ("snaps", Some(serde_json::json!(snap))),
                ("breakOnNext", Some(serde_json::json!(break_on_next))),
                ("userId", user.as_ref().map(|u| serde_json::json!(u))),
                ("sessionId", session_id.map(|id| serde_json::json!(id))),
                (
                    "verbosity",
                    verbosity.as_ref().map(|v| serde_json::json!(v)),
                ),
                (
                    "allowProduction",
                    allow_production.then(|| serde_json::json!(true)),
                ),
            ],
        ),
        SnapshotCommands::Status {
            context,
            allow_production,
        } => snapshot_params(
            "status",
            vec![
                ("context", context.as_ref().map(|c| serde_json::json!(c))),
                (
                    "allowProduction",
                    allow_production.then(|| serde_json::json!(true)),
                ),
            ],
        ),
        SnapshotCommands::Finish {
            context,
            out,
            wait_started,
            after,
            allow_production,
        } => {
            let out_dir = match out {
                Some(dir) => Some(serde_json::json!(absolutize_path(dir)?)),
                None => None,
            };
            snapshot_params(
                "finish",
                vec![
                    ("context", context.as_ref().map(|c| serde_json::json!(c))),
                    ("outputDir", out_dir),
                    (
                        "waitStartedSeconds",
                        wait_started.map(|seconds| serde_json::json!(seconds)),
                    ),
                    (
                        "finishAfterSeconds",
                        after.map(|seconds| serde_json::json!(seconds)),
                    ),
                    (
                        "allowProduction",
                        allow_production.then(|| serde_json::json!(true)),
                    ),
                ],
            )
        }
        SnapshotCommands::List => snapshot_params("list", Vec::new()),
        SnapshotCommands::Show {
            zip,
            vars,
            fields,
            stop,
        } => snapshot_params(
            "show",
            vec![
                ("path", Some(serde_json::json!(absolutize_path(zip)?))),
                ("vars", vars.as_ref().map(|v| serde_json::json!(v))),
                (
                    "fields",
                    (!fields.is_empty()).then(|| serde_json::json!(fields)),
                ),
                ("stop", stop.map(|n| serde_json::json!(n))),
            ],
        ),
    })
}

/// Snapshot and profile requests that call Business Central. Each HTTP call may
/// take 300 s in the daemon, which finishes the request after the client has
/// left, so the 30 s default would report a timeout for a start or finish that
/// still happens.
const BC_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// The default timeout for a snapshot subcommand. `None` keeps the client
/// default. `--timeout-ms` still overrides it.
fn snapshot_timeout(subcmd: &SnapshotCommands) -> Option<std::time::Duration> {
    match subcmd {
        SnapshotCommands::Start { .. } | SnapshotCommands::Status { .. } => {
            Some(BC_REQUEST_TIMEOUT)
        }
        // The wait for the session comes on top of the calls to the server.
        SnapshotCommands::Finish {
            wait_started,
            after,
            ..
        } => Some(
            BC_REQUEST_TIMEOUT
                + std::time::Duration::from_secs(wait_started.unwrap_or(0) + after.unwrap_or(0)),
        ),
        _ => None,
    }
}

/// The default timeout for a profile subcommand, as [`snapshot_timeout`].
fn profile_timeout(subcmd: &ProfileCommands) -> Option<std::time::Duration> {
    match subcmd {
        ProfileCommands::Start { .. }
        | ProfileCommands::Status { .. }
        | ProfileCommands::Stop { .. } => Some(BC_REQUEST_TIMEOUT),
        _ => None,
    }
}

pub fn cmd_snapshot(subcmd: &SnapshotCommands, json: bool) -> ExitCode {
    let mut params = match snapshot_request(subcmd) {
        Ok(params) => params,
        Err(error) => return report_error(&error, json),
    };
    if json {
        if let SnapshotCommands::Show { .. } = subcmd {
            params["json"] = serde_json::json!(true);
        }
    }
    let connection = match subcmd {
        SnapshotCommands::Show { .. } => connect_local(None),
        _ => connect(None),
    };
    let mut client = match connection {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    if let Some(timeout) = snapshot_timeout(subcmd) {
        set_command_timeout(&mut client, timeout);
        if let SnapshotCommands::Start { .. } = subcmd {
            // The daemon sends no attach it could not answer within this wait.
            params["budgetMs"] = serde_json::json!(command_timeout(timeout).as_millis() as u64);
        }
    }
    match request_checked(&mut client, "snapshot", Some(params)) {
        Ok(result) => {
            let exit = match subcmd {
                SnapshotCommands::Status { .. } => status_exit_code(&result),
                _ => ExitCode::SUCCESS,
            };
            if json {
                print_json(&result);
                return exit;
            }
            match subcmd {
                SnapshotCommands::Start { .. } => print!("{}", snapshot_start_text(&result)),
                SnapshotCommands::Status { .. } => print!("{}", snapshot_status_text(&result)),
                SnapshotCommands::Finish { .. } => print!("{}", snapshot_finish_text(&result)),
                SnapshotCommands::List => {
                    let sessions = result
                        .get("sessions")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if sessions.is_empty() {
                        eprintln!("No snapshot sessions on this machine.");
                    } else {
                        print!("{}", snapshot_sessions_text(&sessions));
                    }
                }
                SnapshotCommands::Show { .. } => {
                    let text = text_field_raw(&result, "text");
                    println!("{}", terminal_lines(&text));
                }
            }
            exit
        }
        Err(e) => report_error(&e, json),
    }
}

/// One `debug breakpoint` result row. An unverified row carries the server's
/// reason in `message` (journey-08).
fn breakpoint_line(bp: &Value) -> String {
    let line = bp.get("line").and_then(Value::as_u64).unwrap_or(0);
    let verified = bp.get("verified").and_then(Value::as_bool).unwrap_or(false);
    if verified {
        return format!("Breakpoint at line {line}: verified");
    }
    match bp.get("message").and_then(Value::as_str) {
        Some(message) if !message.trim().is_empty() => format!(
            "Breakpoint at line {line}: unverified ({})",
            text_field(bp, "message", "")
        ),
        _ => format!("Breakpoint at line {line}: unverified"),
    }
}

/// The string at `key` without escaping, for text escaped line by line at the print site.
fn text_field_raw(result: &Value, key: &str) -> String {
    result
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// What `profile stop` prints.
fn profile_stop_text(result: &Value) -> String {
    let mut out = String::new();
    if result.get("zipPath").and_then(Value::as_str).is_none() {
        let _ = writeln!(out, "{}", text_field(result, "message", "No profile."));
        return out;
    }
    let _ = writeln!(
        out,
        "Profiling stopped. Zip: {}",
        text_field(result, "zipPath", "?")
    );
    match result.get("profilePath").and_then(Value::as_str) {
        Some(path) => {
            let path = terminal_text(path);
            let _ = writeln!(out, "Profile: {path}");
            let _ = writeln!(out, "{}", text_field(result, "message", ""));
            if profile_has_times(result) {
                let _ = writeln!(out, "Analyze with: al-explorer profile analyze {path}");
            }
        }
        None => {
            let _ = writeln!(
                out,
                "{}",
                text_field(result, "message", "No .alcpuprofile.")
            );
        }
    }
    out.push_str(&warning_lines(result));
    out
}

pub fn cmd_profile(subcmd: &ProfileCommands, json: bool) -> ExitCode {
    match subcmd {
        ProfileCommands::Start {
            config,
            break_on_next,
            kind,
            interval,
            user,
            session_id,
            allow_production,
        } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            let budget = profile_timeout(subcmd).map(command_timeout);
            if let Some(timeout) = profile_timeout(subcmd) {
                set_command_timeout(&mut client, timeout);
            }
            let mut params = snapshot_params(
                "start",
                vec![
                    ("config", config.as_ref().map(|c| serde_json::json!(c))),
                    ("breakOnNext", Some(serde_json::json!(break_on_next))),
                    ("kind", Some(serde_json::json!(kind))),
                    ("interval", interval.map(|i| serde_json::json!(i))),
                    ("userId", user.as_ref().map(|u| serde_json::json!(u))),
                    ("sessionId", session_id.map(|id| serde_json::json!(id))),
                    (
                        "allowProduction",
                        allow_production.then(|| serde_json::json!(true)),
                    ),
                ],
            );
            if let Some(budget) = budget {
                params["budgetMs"] = serde_json::json!(budget.as_millis() as u64);
            }
            match request_checked(&mut client, "profiling", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        let context = text_field(&result, "debuggingContext", "?");
                        let profile = text_field(&result, "profile", "?");
                        println!("Profiling started: context={context} ({profile})");
                        eprintln!("Run `al-explorer profile stop --context {context}` when done.");
                        let mut out = String::new();
                        out.push_str(&warning_lines(&result));
                        print!("{out}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }

        ProfileCommands::Status {
            context,
            allow_production,
        } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            if let Some(timeout) = profile_timeout(subcmd) {
                set_command_timeout(&mut client, timeout);
            }
            let params = snapshot_params(
                "status",
                vec![
                    ("context", context.as_ref().map(|c| serde_json::json!(c))),
                    (
                        "allowProduction",
                        allow_production.then(|| serde_json::json!(true)),
                    ),
                ],
            );
            match request_checked(&mut client, "profiling", Some(params)) {
                Ok(result) => {
                    let exit = status_exit_code(&result);
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", snapshot_status_text(&result));
                    }
                    exit
                }
                Err(e) => report_error(&e, json),
            }
        }

        ProfileCommands::Stop {
            context,
            out,
            allow_production,
        } => {
            let mut client = match connect(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            if let Some(timeout) = profile_timeout(subcmd) {
                set_command_timeout(&mut client, timeout);
            }
            let out_dir = match out {
                Some(dir) => match absolutize_path(dir) {
                    Ok(dir) => Some(serde_json::json!(dir)),
                    Err(error) => return report_error(&error, json),
                },
                None => None,
            };
            let params = snapshot_params(
                "stop",
                vec![
                    ("context", context.as_ref().map(|c| serde_json::json!(c))),
                    ("outputDir", out_dir),
                    (
                        "allowProduction",
                        allow_production.then(|| serde_json::json!(true)),
                    ),
                ],
            );
            match request_checked(&mut client, "profiling", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", profile_stop_text(&result));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => report_error(&e, json),
            }
        }

        ProfileCommands::Analyze { path, top } => {
            let mut client = match connect_local(None) {
                Ok(c) => c,
                Err(e) => return report_error(&e, json),
            };
            if let Some(timeout) = profile_timeout(subcmd) {
                set_command_timeout(&mut client, timeout);
            }
            let path = match absolutize_path(path) {
                Ok(path) => path,
                Err(error) => return report_error(&error, json),
            };
            let params = serde_json::json!({
                "cmd": "analyze",
                "path": path,
                "topN": top,
            });
            match request_checked(&mut client, "profiling", Some(params)) {
                Ok(result) => {
                    if json {
                        print_json(&result);
                    } else {
                        print!("{}", profile_analysis_text(&result));
                    }
                    if profile_has_times(&result) {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => report_error(&e, json),
            }
        }
    }
}

#[cfg(test)]
mod debug_stop_exit_code_tests {
    use super::{debug_stop_actually_stopped, stop_failure_json, stop_failure_line, stop_params};

    #[test]
    fn stopped_status_is_success() {
        assert!(debug_stop_actually_stopped("stopped"));
    }

    #[test]
    fn forgotten_status_is_success() {
        assert!(debug_stop_actually_stopped("forgotten"));
    }

    #[test]
    fn no_active_session_status_is_not_success() {
        assert!(!debug_stop_actually_stopped("no active debug session"));
    }

    #[test]
    fn unknown_status_is_not_success() {
        assert!(!debug_stop_actually_stopped("?"));
    }

    #[test]
    fn stop_without_a_session_goes_to_stderr() {
        let status = "no active debug session";
        let line = stop_failure_line(status);
        assert!(line.contains("no active debug session"), "{line}");
        assert!(!debug_stop_actually_stopped(status));
    }

    #[test]
    fn stop_without_a_session_has_an_error_key_in_json() {
        let object = stop_failure_json("no active debug session");
        let error = object["error"].as_str().expect("an error string");
        assert!(error.contains("no active debug session"), "{error}");
        assert_eq!(object["status"], "no active debug session");
    }

    #[test]
    fn stop_sends_the_forget_flag() {
        assert_eq!(stop_params(true)["forget"], true);
        assert_eq!(stop_params(false)["forget"], false);
    }
}

#[cfg(test)]
mod debug_start_and_status_tests {
    use std::process::ExitCode;

    use serde_json::json;

    use super::{debug_start_text, status_exit_code};

    #[test]
    fn debug_start_text_prints_the_browser_url() {
        let result = json!({
            "session": "abc",
            "status": "Started",
            "browserUrl": "http://localhost:1234/bind",
            "debugContext": "abc@node1",
        });
        let text = debug_start_text(&result);
        assert!(text.contains("test-run <codeunit ID> --live --debug-context abc@node1"));
        assert!(text.contains("Debug session started: abc (status: Started)"));
        assert!(text.contains("Open this URL to bind the session: http://localhost:1234/bind"));
    }

    #[test]
    fn debug_start_text_omits_the_url_without_browser_url() {
        let result = json!({ "session": "abc", "status": "Started" });
        assert!(!debug_start_text(&result).contains("Open this URL"));
    }

    #[test]
    fn failed_status_exits_one() {
        assert!(status_exit_code(&json!({ "status": "Failed" })) == ExitCode::FAILURE);
    }

    #[test]
    fn started_status_exits_zero() {
        assert!(status_exit_code(&json!({ "status": "Started" })) == ExitCode::SUCCESS);
    }
}

#[cfg(test)]
mod terminal_text_tests {
    use super::{
        breakpoint_line, debug_eval_line, debug_state_text, debug_step_text, hotspots_text,
        snapshot_sessions_text, snapshot_start_text,
    };

    const COLOURED: &str = "Bad\u{1b}[31m Name\u{1b}[0m";
    const TITLE: &str = "Sec7 Caller\u{1b}]0;pwned\u{7}";
    const CLEAR: &str = "Sec7 Tests\u{1b}[2J";

    #[test]
    fn unverified_breakpoint_prints_its_reason() {
        let bp =
            serde_json::json!({"line": 21, "verified": false, "message": "no object\u{1b}[31m"});
        let text = breakpoint_line(&bp);
        assert!(text.starts_with("Breakpoint at line 21: unverified (no object"));
        assert!(!text.contains('\u{1b}'));
        assert_eq!(
            breakpoint_line(&serde_json::json!({"line": 3, "verified": true})),
            "Breakpoint at line 3: verified"
        );
        assert_eq!(
            breakpoint_line(&serde_json::json!({"line": 4, "verified": false, "message": ""})),
            "Breakpoint at line 4: unverified"
        );
    }

    fn assert_escaped(text: &str) {
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert!(text.contains(r"Sec7 Tests\u{1b}[2J"), "got: {text}");
    }

    #[test]
    fn debugger_frames_variables_and_values_print_escaped() {
        let state = serde_json::json!({
            "status": "paused", "sessionId": "s1",
            "location": {"file": CLEAR, "line": 3, "procedure": COLOURED},
            "variables": [{"name": COLOURED, "value": TITLE, "typeName": CLEAR}]
        });
        let text = debug_state_text(&state);
        assert_escaped(&text);
        assert!(
            text.contains(
                r"    Bad\u{1b}[31m Name\u{1b}[0m: Sec7 Tests\u{1b}[2J = Sec7 Caller\u{1b}]0;pwned\u{7}"
            ),
            "got: {text}"
        );

        let eval = serde_json::json!({"result": CLEAR, "typeName": TITLE});
        assert_escaped(&debug_eval_line(&eval));

        let step = serde_json::json!({"status": COLOURED, "location": {"file": CLEAR, "line": 9}});
        assert_eq!(
            debug_step_text(&step),
            "Stepped. Status: Bad\\u{1b}[31m Name\\u{1b}[0m\n  at Sec7 Tests\\u{1b}[2J:9\n"
        );
    }

    #[test]
    fn snapshot_ids_and_profile_procedures_print_escaped() {
        let sessions = [serde_json::json!({
            "debuggingContext": CLEAR, "lastStatus": TITLE, "createdAt": 10
        })];
        assert_escaped(&snapshot_sessions_text(&sessions));
        let started = serde_json::json!({
            "debuggingContext": "c", "attachKind": "UserSession",
            "snappoints": [{"objectType": "Codeunit", "id": 1, "line": 2,
                "condition": CLEAR, "origin": "object id"}],
            "warnings": [CLEAR]
        });
        let text = snapshot_start_text(&started);
        assert_escaped(&text);

        let spots = [serde_json::json!({
            "procedure": CLEAR, "object": COLOURED,
            "selfTimeMs": 1.0, "totalTimeMs": 2.0, "hitCount": 3
        })];
        let text = hotspots_text(&spots);
        assert_escaped(&text);
        assert!(
            text.contains(r"Sec7 Tests\u{1b}[2J (Bad\u{1b}[31m Name\u{1b}[0m)"),
            "got: {text}"
        );
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::{BC_REQUEST_TIMEOUT, profile_timeout, snapshot_timeout};
    use crate::cli::{ProfileCommands, SnapshotCommands};

    #[test]
    fn snapshot_and_profile_commands_use_the_long_timeout() {
        let status = SnapshotCommands::Status {
            context: None,
            allow_production: false,
        };
        assert_eq!(snapshot_timeout(&status), Some(BC_REQUEST_TIMEOUT));
        assert_eq!(snapshot_timeout(&SnapshotCommands::List), None);
        let profile_status = ProfileCommands::Status {
            context: None,
            allow_production: false,
        };
        assert_eq!(profile_timeout(&profile_status), Some(BC_REQUEST_TIMEOUT));
        let analyze = ProfileCommands::Analyze {
            path: "p.json".to_string(),
            top: 5,
        };
        assert_eq!(profile_timeout(&analyze), None);
        assert_eq!(BC_REQUEST_TIMEOUT.as_secs(), 600);
    }
}
