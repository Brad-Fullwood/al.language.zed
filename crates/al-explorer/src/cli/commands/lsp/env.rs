//! Environment & cache commands: version, cache clearing, setup/doctor health checks, and symbol downloads.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::cli::commands::*;

pub fn cmd_version(json: bool) -> ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    if json {
        print_json(&serde_json::json!({ "version": version }));
    } else {
        println!("al {version}");
    }
    ExitCode::SUCCESS
}

pub fn cmd_clear_cache(json: bool) -> ExitCode {
    // The authoritative cache directory is `~/.cache/al-lsp/index/` — that's
    // what the daemon's `clearCache` endpoint deletes. When a daemon is
    // running, treat its JSON response as the source of truth (path,
    // existed, deleted, error). When no daemon is running, fall back to
    // clearing the same directory locally so the command still works.
    let index_dir = al_lsp_index_dir();

    if let Ok(mut client) = connect(None) {
        match request_checked(&mut client, "clearCache", None) {
            Ok(value) => {
                let existed = value
                    .get("existed")
                    .and_then(|field| field.as_bool())
                    .unwrap_or(false);
                let deleted = value
                    .get("deleted")
                    .and_then(|field| field.as_bool())
                    .unwrap_or(false);
                let exit_code = cache_clear_exit_code(
                    existed,
                    deleted,
                    value.get("error").is_some_and(|error| !error.is_null()),
                );
                if json {
                    print_json(&value);
                } else {
                    let path = text_field(&value, "path", "<unknown>");
                    if !existed {
                        eprintln!("Cache directory does not exist: {path}");
                    } else if deleted {
                        eprintln!("Cleared cache: {path} (via daemon)");
                    } else {
                        let err = text_field(&value, "error", "unknown error");
                        eprintln!("Daemon failed to clear cache at {path}: {err}");
                        return ExitCode::FAILURE;
                    }
                }
                return exit_code;
            }
            Err(e) => {
                eprintln!(
                    "Daemon clearCache request failed ({}); falling back to local removal.",
                    terminal_text(&e)
                );
            }
        }
    }

    let existed = index_dir.exists();
    let mut deleted = false;
    let mut error: Option<String> = None;
    if existed {
        match std::fs::remove_dir_all(&index_dir) {
            Ok(()) => deleted = true,
            Err(e) => error = Some(e.to_string()),
        }
    }
    let local_failed = error.is_some();
    let shown_dir = terminal_text(&index_dir.display().to_string());

    if json {
        print_json(&serde_json::json!({
            "deleted": deleted,
            "existed": existed,
            "path": index_dir.display().to_string(),
            "daemonNotified": false,
            "error": error,
        }));
    } else if !existed {
        eprintln!("Cache directory does not exist: {shown_dir}");
    } else if deleted {
        eprintln!("Cleared cache: {shown_dir}");
    } else {
        eprintln!(
            "Failed to clear cache at {shown_dir}: {}",
            terminal_text(error.as_deref().unwrap_or("unknown error"))
        );
        return ExitCode::FAILURE;
    }
    if local_failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// How long `daemon-shutdown` waits for the endpoint to stop accepting.
///
/// The daemon drains in-flight connections for up to 10 s before its listener
/// closes, so a caller that must know it is gone waits past that. A
/// `SessionEnd` hook is one such caller.
const SHUTDOWN_ENDPOINT_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

pub fn cmd_daemon_shutdown(json: bool) -> ExitCode {
    let root = match task_project_root() {
        Ok(root) => root,
        Err(error) => return report_error(&error, json),
    };
    let mut client = match al_protocol::DaemonClient::connect_existing(&root) {
        Ok(client) => client,
        Err(_) => {
            if json {
                print_json(&serde_json::json!({
                    "stopped": false,
                    "wasRunning": false,
                    "project": root,
                }));
            } else {
                eprintln!(
                    "No daemon is running for {}",
                    terminal_text(&root.display().to_string())
                );
            }
            return ExitCode::SUCCESS;
        }
    };
    if let Err(error) = request_checked(&mut client, "shutdown", None) {
        return report_error(&format!("daemon shutdown failed: {error}"), json);
    }
    drop(client);

    // The daemon acknowledges `shutdown` before it stops listening, so a
    // caller that returns here races the dying daemon: the next command can
    // still connect to it, and it can still be holding gigabytes. Wait until
    // nothing answers on the endpoint. A leftover socket file is not the
    // signal — on Unix it outlives a killed daemon and is removed a moment
    // after an orderly stop — so this waits on the connect instead.
    if let Some(endpoint) = al_protocol::socket_path(&root) {
        if !al_protocol::wait_for_endpoint_closed(&endpoint, SHUTDOWN_ENDPOINT_WAIT) {
            return report_error(
                &format!(
                    "the daemon for {} accepted shutdown but was still answering on {} after \
                     {}s. Something is holding it: check `al-explorer --json status` for work in \
                     flight, or stop the `al-lsp daemon` process for this project.",
                    root.display(),
                    endpoint.display(),
                    SHUTDOWN_ENDPOINT_WAIT.as_secs()
                ),
                json,
            );
        }
    }

    if json {
        print_json(&serde_json::json!({
            "stopped": true,
            "wasRunning": true,
            "project": root,
        }));
    } else {
        eprintln!(
            "Stopped daemon for {}",
            terminal_text(&root.display().to_string())
        );
    }
    ExitCode::SUCCESS
}

fn al_lsp_index_dir() -> PathBuf {
    al_types::cache_root_or_tmp().join("index")
}

fn cache_clear_exit_code(existed: bool, deleted: bool, has_error: bool) -> ExitCode {
    if has_error || (existed && !deleted) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn fetch_setup_result(json: bool) -> Result<serde_json::Value, ExitCode> {
    let mut client = connect_local(None).map_err(|e| report_error(&e, json))?;
    request_checked(&mut client, "setup", None).map_err(|e| report_error(&e, json))
}

pub fn cmd_setup(json: bool) -> ExitCode {
    let result = match fetch_setup_result(json) {
        Ok(r) => r,
        Err(code) => return code,
    };
    if json {
        print_json(&result);
    } else {
        let altool = result
            .get("altoolInstalled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let dotnet = result.get("dotnetVersion").and_then(|v| v.as_str());
        let tc = result.get("toolchain");
        if altool {
            let null = serde_json::Value::Null;
            let tc = tc.unwrap_or(&null);
            let version = text_field(tc, "version", "unknown");
            let alc = text_field(tc, "alc", "?");
            println!("[OK] ALTool v{version}");
            println!("     alc: {alc}");
        } else {
            println!("[!!] ALTool NOT installed");
            println!(
                "     Install: dotnet tool install --global Microsoft.Dynamics.BusinessCentral.Development.Tools"
            );
        }
        if let Some(v) = dotnet {
            println!("[OK] .NET SDK {}", terminal_text(v));
        } else {
            println!("[!!] .NET SDK not found");
        }
    }
    // `setup` printed `[!!] ALTool NOT installed` and still exited 0, while
    // `doctor` returns FAILURE for the identical payload.
    doctor_exit_code(&result)
}

pub fn cmd_doctor(json: bool) -> ExitCode {
    let result = match fetch_setup_result(json) {
        Ok(r) => r,
        Err(code) => return code,
    };
    print_doctor(&result, json)
}

fn print_doctor(result: &serde_json::Value, json: bool) -> ExitCode {
    let exit_code = doctor_exit_code(result);
    if json {
        print_json(result);
        return exit_code;
    }
    let checks = [
        (
            "ALTool",
            result
                .get("altoolInstalled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        ),
        (
            ".NET SDK",
            result
                .get("dotnetVersion")
                .and_then(|value| value.as_str())
                .is_some(),
        ),
        (
            "Project",
            result
                .get("project")
                .and_then(|value| value.as_object())
                .is_some(),
        ),
    ];
    let mut any_failed = false;
    for (name, ok) in &checks {
        let status = if *ok { "[OK]" } else { "[!!]" };
        println!("{status} {name}");
        if !ok {
            any_failed = true;
        }
    }
    let symbols = result
        .get("indexedSymbols")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let files = result
        .get("workspaceFiles")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    // distinguish "real misconfiguration" (ALTool / .NET / project
    // missing) from "daemon still loading" (only the indexedSymbols /
    // workspaceFiles counts are zero) so the CLI exit code reflects the
    // actual category. Previously, both returned ExitCode::FAILURE, which
    // confused scripted callers — they couldn't distinguish a transient
    // startup race from a real broken setup.
    let mut transient_loading = false;
    if symbols > 0 && files > 0 {
        println!(
            "[OK] {} symbols indexed, {} workspace files",
            symbols, files
        );
    } else {
        println!(
            "[..] {} symbols indexed, {} workspace files — daemon may still be loading",
            symbols, files
        );
        transient_loading = true;
    }
    for line in dependency_warnings(&result["project"]) {
        println!("{}", terminal_text(&line));
    }
    if let Some(notes) = result["launchTargets"].as_array() {
        for note in notes.iter().filter_map(serde_json::Value::as_str) {
            println!("[info] {}", terminal_text(note));
        }
    }
    debug_assert_eq!(
        exit_code,
        if any_failed {
            ExitCode::FAILURE
        } else if transient_loading {
            ExitCode::from(75)
        } else {
            ExitCode::SUCCESS
        }
    );
    exit_code
}

fn dependency_warnings(project: &serde_json::Value) -> Vec<String> {
    let Some(issues) = project["dependencyIssues"].as_array() else {
        return Vec::new();
    };
    let root = text_field(project, "root", "selected project");
    issues
        .iter()
        .map(|issue| {
            let versions = issue["availableVersions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(terminal_text)
                .collect::<Vec<_>>();
            let available = if versions.is_empty() {
                "none identified".into()
            } else {
                versions.join(", ")
            };
            format!(
                "[warn] {root} — {} ({}) {}. Requires >= {}, available {available}. {}",
                text_field(issue, "name", "Dependency"),
                text_field(issue, "appId", "unknown ID"),
                text_field(issue, "status", "unresolved"),
                text_field(issue, "requiredVersion", "?"),
                text_field(issue, "advice", "")
            )
        })
        .collect()
}

pub(crate) fn doctor_exit_code(result: &serde_json::Value) -> ExitCode {
    let configured = result
        .get("altoolInstalled")
        .and_then(|value| value.as_bool())
        == Some(true)
        && result
            .get("dotnetVersion")
            .and_then(|value| value.as_str())
            .is_some()
        && result
            .get("project")
            .and_then(|value| value.as_object())
            .is_some();
    if !configured {
        return ExitCode::FAILURE;
    }

    let indexed = result
        .get("indexedSymbols")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let files = result
        .get("workspaceFiles")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    if indexed == 0 || files == 0 {
        // EX_TEMPFAIL: configured correctly, but the daemon has not completed
        // its initial workspace/package load yet.
        ExitCode::from(75)
    } else {
        ExitCode::SUCCESS
    }
}

pub fn cmd_download_symbols(
    project_dir: Option<&str>,
    source: Option<&str>,
    json: bool,
) -> ExitCode {
    let source = source.unwrap_or("nuget");
    if !matches!(source, "nuget" | "server") {
        return report_error(
            &format!("invalid symbol source '{source}'; expected 'nuget' or 'server'"),
            json,
        );
    }
    let mut client = match connect(project_dir) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    // Symbol downloads may transfer large packages from NuGet or BC.
    set_command_timeout(&mut client, std::time::Duration::from_secs(900));
    let params = serde_json::json!({
        "source": source,
    });
    match request_checked(&mut client, "downloadSymbols", Some(params)) {
        Ok(result) => {
            if json {
                print_json(&result);
            } else {
                let downloaded = result
                    .get("downloaded")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let failed = result.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
                let source_name = text_field(&result, "source", "nuget");
                eprint!("{}", download_results_text(&result));
                if let Some(message) = result["versionChoice"]["message"].as_str() {
                    eprintln!("{}", terminal_text(message));
                }
                let skipped = result.get("skipped").and_then(|v| v.as_u64()).unwrap_or(0);
                eprintln!(
                    "\n{downloaded} downloaded, {skipped} already present, {failed} failed (source: {source_name})"
                );
                if result.get("hint").is_some_and(|v| v.is_string()) {
                    eprintln!("{}", text_field(&result, "hint", ""));
                }
            }
            if result.get("failed").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
                // A tenant guard refusal exits 3, as `report_error` does.
                let refused = result["results"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["error"]
                            .as_str()
                            .is_some_and(|e| e.contains(al_bc::tenant_guard::REFUSAL_PREFIX))
                    })
                });
                if refused {
                    ExitCode::from(3)
                } else {
                    ExitCode::FAILURE
                }
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => report_error(&e, json),
    }
}

/// One line per package a symbol download fetched, skipped or failed on.
/// Package names come from `app.json` and from the symbol server.
fn download_results_text(result: &serde_json::Value) -> String {
    let mut out = String::new();
    for r in result
        .get("results")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let name = text_field(r, "name", "?");
        let path = text_field(r, "path", "");
        match r.get("status").and_then(|v| v.as_str()).unwrap_or("?") {
            "ok" => {
                let note = text_field(r, "note", "");
                let gap = if note.is_empty() { "" } else { ": " };
                let _ = writeln!(out, "[OK] {name} -> {path}{gap}{note}");
            }
            "skipped" => {
                let note = text_field(r, "note", "already present");
                let _ = writeln!(out, "[--] {name}: {note} ({path})");
            }
            _ => {
                let err = text_field(r, "error", "unknown");
                let _ = writeln!(out, "[!!] {name} — {err}");
            }
        }
    }
    out
}

#[cfg(test)]
mod terminal_text_tests {
    use super::download_results_text;

    #[test]
    fn download_symbols_prints_package_names_and_errors_escaped() {
        let result = serde_json::json!({"results": [
            {"name": "Sec7 Tests\u{1b}[2J", "status": "ok", "path": ".alpackages/a.app"},
            {"name": "Base", "status": "ok", "path": "d.app", "note": "now with\u{7} source"},
            {"name": "Bad\u{1b}[31m Name\u{1b}[0m", "status": "skipped", "path": "b\u{7}.app"},
            {"name": "c", "status": "failed", "error": "Sec7 Caller\u{1b}]0;pwned\u{7}"}
        ]});
        let text = download_results_text(&result);
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert_eq!(
            text,
            "[OK] Sec7 Tests\\u{1b}[2J -> .alpackages/a.app\n\
             [OK] Base -> d.app: now with\\u{7} source\n\
             [--] Bad\\u{1b}[31m Name\\u{1b}[0m: already present (b\\u{7}.app)\n\
             [!!] c — Sec7 Caller\\u{1b}]0;pwned\\u{7}\n"
        );
    }
}

#[cfg(test)]
mod clear_cache_tests {
    use super::*;

    #[test]
    fn al_lsp_index_dir_targets_index_subdir() {
        // The root comes from `al_types::cache_root_or_tmp` (AL_LSP_CACHE_DIR,
        // or a per-process temp dir inside cargo test), so only the shape is
        // asserted here: the `index` folder directly under that root.
        let dir = al_lsp_index_dir();
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("index"));
        assert_eq!(dir.parent(), Some(al_types::cache_root_or_tmp().as_path()));
    }

    #[test]
    fn al_lsp_index_dir_is_not_packages_subdir() {
        let dir = al_lsp_index_dir();
        let s = dir.to_string_lossy();
        assert!(
            !s.ends_with("/al-lsp/packages") && !s.ends_with("\\al-lsp\\packages"),
            "clear-cache must not resolve to the packages directory: {s}"
        );
    }

    #[test]
    fn doctor_warnings_include_scope_versions_and_safe_advice() {
        assert!(dependency_warnings(&serde_json::json!({})).is_empty());
        let project = serde_json::json!({"root":"Demo/Consumer","dependencyIssues":[{
            "name":"Lib\nName","appId":"abc","status":"incompatible","requiredVersion":"2.10",
            "availableVersions":["2.8","2.9"],"advice":"Update symbols."
        }]});
        let lines = dependency_warnings(&project);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\n'));
        assert!(lines[0].contains("Demo/Consumer"));
        assert!(
            lines[0].contains(
                "(abc) incompatible. Requires >= 2.10, available 2.8, 2.9. Update symbols."
            )
        );
    }

    #[test]
    fn doctor_status_is_identical_for_human_and_json_callers() {
        let healthy = serde_json::json!({
            "launchTargets": ["Different environmentName."],
            "altoolInstalled": true,
            "dotnetVersion": "10.0.100",
            "project": {"root":"Demo/Consumer","dependencyIssues":[{
                "appId":"aaaaaaaa-0000-4000-8000-000000000001","name":"Library",
                "status":"incompatible","requiredVersion":"2.10.0.0",
                "availableVersions":["2.9.0.0"],"advice":"Update symbols."
            }]},
            "indexedSymbols": 1,
            "workspaceFiles": 1,
        });
        assert_eq!(doctor_exit_code(&healthy), ExitCode::SUCCESS);
        assert_eq!(print_doctor(&healthy, false), ExitCode::SUCCESS);
        assert_eq!(print_doctor(&healthy, true), ExitCode::SUCCESS);

        let loading = serde_json::json!({
            "altoolInstalled": true,
            "dotnetVersion": "10.0.100",
            "project": {},
            "indexedSymbols": 0,
            "workspaceFiles": 1,
        });
        assert_eq!(doctor_exit_code(&loading), ExitCode::from(75));

        for broken in [
            serde_json::json!({
                "altoolInstalled": false,
                "dotnetVersion": "10.0.100",
                "project": {},
                "indexedSymbols": 1,
                "workspaceFiles": 1,
            }),
            serde_json::json!({
                "altoolInstalled": true,
                "dotnetVersion": null,
                "project": {},
                "indexedSymbols": 1,
                "workspaceFiles": 1,
            }),
            serde_json::json!({
                "altoolInstalled": true,
                "dotnetVersion": "10.0.100",
                "project": null,
                "indexedSymbols": 1,
                "workspaceFiles": 1,
            }),
        ] {
            assert_eq!(doctor_exit_code(&broken), ExitCode::FAILURE);
        }
    }

    #[test]
    fn cache_clear_failure_is_not_hidden_by_json_output() {
        assert_eq!(cache_clear_exit_code(true, false, true), ExitCode::FAILURE);
        assert_eq!(cache_clear_exit_code(true, false, false), ExitCode::FAILURE);
        assert_eq!(cache_clear_exit_code(true, true, false), ExitCode::SUCCESS);
        assert_eq!(
            cache_clear_exit_code(false, false, false),
            ExitCode::SUCCESS
        );
    }
}
