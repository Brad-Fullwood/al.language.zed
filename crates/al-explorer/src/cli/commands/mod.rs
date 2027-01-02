pub mod build;
pub mod debug;
pub mod insight;
pub mod journey;
pub mod lsp;
mod response_contract;
pub mod stack;
pub mod tenant_prompt;
mod terminal;
pub mod trust;

use std::path::PathBuf;
use std::process::ExitCode;

use serde::Serialize;

use al_protocol::DaemonClient;

/// Whether `--compact` was passed, set once by `cli::run`.
static COMPACT_JSON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Print JSON on one line from here on.
///
/// Indentation was 43% of the bytes of the largest measured answer:
/// `by-id codeunit 80` was 552,710 bytes pretty-printed and 315,393 compact,
/// for the same content.
pub fn set_compact_json(compact: bool) {
    COMPACT_JSON.store(compact, std::sync::atomic::Ordering::Relaxed);
}

pub fn print_json<T: Serialize>(value: &T) {
    match json_text(value) {
        Ok(json) => println!("{json}"),
        Err(e) => eprintln!(
            "{{\"error\":\"serialization failed: {}\"}}",
            terminal_text(&e.to_string())
        ),
    }
}

/// The JSON `print_json` writes for `value`, on one line under `--compact`.
fn json_text<T: Serialize>(value: &T) -> serde_json::Result<String> {
    if COMPACT_JSON.load(std::sync::atomic::Ordering::Relaxed) {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    }
}

/// "1 subscriber", "2 subscribers": a count with its noun in the right number.
pub fn count_text(count: usize, noun: &str) -> String {
    let noun = terminal_text(noun);
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Whether an object kind (as the daemon serializes it) carries a
/// developer-assigned numeric ID in AL syntax. Interfaces, profiles, page
/// customizations, control add-ins, entitlements, and .NET packages are
/// declared without one — for some of these the symbol packages store an
/// internal compiler hash in the `Id` slot, which must not be displayed
/// as if it were a real object ID.
pub fn kind_has_numeric_id(kind: &str) -> bool {
    !matches!(
        kind,
        "Interface"
            | "Profile"
            | "ProfileExtension"
            | "PageCustomization"
            | "ControlAddIn"
            | "Entitlement"
            | "DotNet"
    )
}

/// Resolve `lint`'s positional file arguments (`#[arg(num_args = 0..)]`) into
/// the list of files that should actually be linted.
///
/// The `Vec<String>` exists to work around Zed's `$ZED_FILE` expansion
/// splitting a single path containing spaces across multiple argv entries —
/// the original fix always joined every argument with `" "` to reconstruct
/// that one path. That silently broke the equally legitimate multi-file
/// invocation `al-explorer lint A.al B.al`, which resolved to the bogus
/// single path `"A.al B.al"` and failed instead of linting two files.
///
/// Disambiguate by checking the filesystem: a single argument is always one
/// file; for two or more, only treat them as fragments of one space-split
/// path when that reconstructed path exists and the arguments do not all
/// name real files. Two explicitly named files take precedence.
pub fn resolve_lint_targets(file: &[String]) -> Vec<String> {
    match file.len() {
        0 => Vec::new(),
        1 => vec![file[0].clone()],
        _ => {
            let joined = file.join(" ");
            if std::path::Path::new(&joined).exists()
                && !file.iter().all(|path| std::path::Path::new(path).exists())
            {
                vec![joined]
            } else {
                file.to_vec()
            }
        }
    }
}

/// Make a user-supplied path absolute relative to the current working
/// directory, without requiring the target to exist yet.
///
/// Daemon endpoints (`newProject`, `profiling analyze`, snapshot/profile
/// `outputDir`, …) reject relative paths with `"… must be an absolute
/// path"`. The CLI accepts shell-style relative paths like `MyApp` or
/// `trace.alcpuprofile` because users naturally type them, so the CLI
/// must absolutize before forwarding. `canonicalize()` is
/// unsuitable here because it requires the target to exist; for `new`
/// the directory is being created on the daemon side.
pub fn absolutize_path(input: &str) -> Result<String, String> {
    let p = std::path::Path::new(input);
    if p.is_absolute() {
        return Ok(input.to_string());
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot resolve current directory: {error}"))?;
    Ok(cwd.join(p).to_string_lossy().into_owned())
}

pub fn project_root(project_arg: Option<&str>) -> Result<PathBuf, String> {
    match project_arg {
        Some(project) => Ok(PathBuf::from(project)),
        None => std::env::current_dir()
            .map_err(|error| format!("cannot resolve current project directory: {error}")),
    }
}

/// Resolve a task's working directory before collecting or writing files.
/// Project discovery can take the first child app. A task that writes files
/// must not guess between sibling apps, and init-debug also works before
/// there is a manifest. Avoid scanning package caches just to locate the app.
pub(crate) fn task_project_root() -> Result<PathBuf, String> {
    let cwd = project_root(None)?;
    if let Some(root) = cwd.ancestors().find(|dir| dir.join("app.json").is_file()) {
        return Ok(root.to_path_buf());
    }
    let describe = |error| format!("Cannot inspect {}: {error}", cwd.display());
    let mut selected = None;
    for entry in std::fs::read_dir(&cwd).map_err(describe)? {
        let entry = entry.map_err(describe)?;
        if !entry.file_type().map_err(describe)?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.eq_ignore_ascii_case("node_modules") {
            continue;
        }
        let path = entry.path();
        if path.join("app.json").is_file() && selected.replace(path).is_some() {
            return Err(format!(
                "Multiple AL projects in {}. Run this command from the intended app directory.",
                cwd.display()
            ));
        }
    }
    Ok(selected.unwrap_or(cwd))
}

/// Convert a file path to a file:// URI string.
///
/// Returns `None` when the path cannot be canonicalized (i.e. the file does
/// not exist on disk). Previously this silently fell back to the
/// non-canonicalized path, which produced URIs the daemon could not match
/// against its open-document map and led to mysterious "no result" responses
/// for typo'd paths. Returning `None` lets callers surface a clear error.
pub fn file_to_uri(file: &str) -> Result<String, String> {
    let path = std::path::Path::new(file);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(path)
    };
    let canon = abs
        .canonicalize()
        .map_err(|error| format!("cannot resolve '{}': {error}", abs.display()))?;
    url::Url::from_file_path(&canon)
        .map(|uri| uri.to_string())
        .map_err(|()| {
            format!(
                "path cannot be represented as a file URI: {}",
                canon.display()
            )
        })
}

/// The `--timeout-ms` value for this process, set once by `cli::run`.
///
/// A global rather than a parameter because every one of the ~80 subcommand
/// functions calls [`connect`] and none of them should have to thread a
/// deadline through.
static REQUEST_TIMEOUT_OVERRIDE: std::sync::OnceLock<std::time::Duration> =
    std::sync::OnceLock::new();

/// Record the per-request deadline the caller asked for. Later calls are
/// ignored, so the first (the one `cli::run` makes) wins.
pub fn set_request_timeout_override(millis: u64) {
    if millis > 0 {
        let _ = REQUEST_TIMEOUT_OVERRIDE.set(std::time::Duration::from_millis(millis));
    }
}

/// The deadline a command gets: `--timeout-ms` when the user gave one,
/// otherwise the command's own default.
fn effective_timeout(
    override_: Option<std::time::Duration>,
    default: std::time::Duration,
) -> std::time::Duration {
    override_.unwrap_or(default)
}

/// Set the request deadline of a command with its own default, such as a
/// build or a test run. `--timeout-ms` still wins over that default.
pub fn set_command_timeout(client: &mut DaemonClient, default: std::time::Duration) {
    client.set_request_timeout(command_timeout(default));
}

/// How long the client waits for a command whose default is `default`:
/// `--timeout-ms` when given, else `default`.
pub fn command_timeout(default: std::time::Duration) -> std::time::Duration {
    effective_timeout(REQUEST_TIMEOUT_OVERRIDE.get().copied(), default)
}

/// Write a daemon warning to stderr the first time this process sees it. A
/// command that sends many requests gets the same one with each answer.
fn print_warning_once(warning: &str) {
    static PRINTED: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let first = PRINTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(warning.to_string());
    if first {
        eprintln!("warning: {}", terminal_text(warning));
    }
}

/// Project-local CLI commands resolve a source folder to the owning app.
/// The daemon itself requires the directory containing app.json. Explicit
/// project arguments, tenant operations and cache maintenance retain their
/// original targeting rules.
pub(crate) fn connect_local(project_dir: Option<&str>) -> Result<DaemonClient, String> {
    match project_dir {
        Some(_) => connect(project_dir),
        None => connect_root(task_project_root()?),
    }
}

pub fn connect(project_dir: Option<&str>) -> Result<DaemonClient, String> {
    connect_root(project_root(project_dir)?)
}

fn connect_root(root: PathBuf) -> Result<DaemonClient, String> {
    let connected = match REQUEST_TIMEOUT_OVERRIDE.get() {
        Some(limit) => DaemonClient::connect_within(&root, Some(*limit)),
        None => DaemonClient::connect(&root),
    };
    connected
        .map(|mut client| {
            client.set_warning_handler(print_warning_once);
            if let Some(timeout) = REQUEST_TIMEOUT_OVERRIDE.get() {
                client.set_request_timeout(*timeout);
            }
            client
        })
        .map_err(|e| {
            if e.contains("no daemon was started") {
                e
            } else if e.contains("No such file") || e.contains("Connection refused") {
                format!(
                    "{e}\n\nHint: Is the daemon running? Start it with: al-lsp daemon --project {}",
                    root.display()
                )
            } else if e.contains("Invalid app.json at") {
                format!(
                    "{e}\n\nHint: no valid AL project was found from {}, and the app.json named \
                     above could not be read as one. Run the command from the AL project directory.",
                    root.display()
                )
            } else if e.contains("app.json") {
                format!(
                    "{e}\n\nHint: No AL project found. Ensure app.json exists in {}",
                    root.display()
                )
            } else {
                e
            }
        })
}

pub fn report_error(msg: &str, json: bool) -> ExitCode {
    // A tenant guard refusal exits 3, the code the other Business Central
    // tools use for it.
    let code = if msg.contains(al_bc::tenant_guard::REFUSAL_PREFIX) {
        ExitCode::from(3)
    } else {
        ExitCode::FAILURE
    };
    if json {
        print_json(&serde_json::json!({ "error": msg }));
    } else {
        eprintln!("{}", error_text(msg));
    }
    code
}

/// The text `report_error` writes for `msg` when `--json` is off.
///
/// A daemon error can quote an object or manifest name, so each line is put
/// through [`terminal_text`]. The line breaks stay, because the CLI and the
/// daemon put each hint on a line of its own.
fn error_text(msg: &str) -> String {
    let lines: Vec<String> = msg.split('\n').map(terminal_text).collect();
    format!("Error: {}", lines.join("\n"))
}

/// Text from a daemon result or error, made safe to write to a terminal.
///
/// Object, package and manifest names come from the project's files and from
/// every `.app` under `.alpackages`, so a name may hold an escape sequence
/// that clears the screen or renames the window. Each control character is
/// written as its escape (`\u{1b}`), so the terminal prints it. `--json`
/// output needs none of this, because serde writes the same characters as
/// `\u001b`.
pub(crate) fn terminal_text(text: &str) -> String {
    al_project::trust::escape_controls(text)
}

/// The string at `key` in a result row as [`terminal_text`], or `default`
/// when the row has none.
pub(crate) fn text_field(row: &serde_json::Value, key: &str, default: &str) -> String {
    terminal_text(
        row.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or(default),
    )
}

/// A file system path as [`terminal_text`] writes it. A directory name can
/// hold an escape sequence as well as an object name can.
pub(crate) fn path_text(path: &std::path::Path) -> String {
    terminal_text(&path.display().to_string())
}

/// Text of several lines, such as source code or a DOT graph, as
/// [`terminal_text`] writes it, with its line breaks and tabs kept.
pub(crate) fn terminal_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        let cells: Vec<String> = body.split('\t').map(terminal_text).collect();
        out.push_str(&cells.join("\t"));
        out.push_str(ending);
    }
    out
}

pub fn collect_al_files(dir: &std::path::Path) -> Result<Vec<PathBuf>, String> {
    collect_al_files_for_extension(dir, "al")
}

fn should_visit_source_directory(
    name: &std::ffi::OsStr,
    path: &std::path::Path,
) -> Result<bool, String> {
    if name.as_encoded_bytes().starts_with(b".") || name == "target" || name == "node_modules" {
        return Ok(false);
    }
    if name.to_str().is_none() {
        return Err(format!(
            "source directory has a non-Unicode name: {}",
            path.display()
        ));
    }
    Ok(true)
}

fn collect_al_files_for_extension(
    dir: &std::path::Path,
    extension: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current_dir) = stack.pop() {
        let entries = std::fs::read_dir(&current_dir).map_err(|error| {
            format!(
                "cannot read source directory '{}': {error}",
                current_dir.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "cannot enumerate source directory '{}': {error}",
                    current_dir.display()
                )
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                format!("cannot inspect source path '{}': {error}", path.display())
            })?;
            // Match the workspace file index. Following links can reformat a
            // file twice, leave this project or fail on a dangling shortcut.
            if file_type.is_dir() {
                if should_visit_source_directory(&entry.file_name(), &path)? {
                    stack.push(path);
                }
            } else if file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|value| value.eq_ignore_ascii_case(extension))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

pub fn print_symbol_entries(result: &serde_json::Value) {
    print!("{}", symbol_entries_text(result));
}

/// The text `print_symbol_entries` writes for an `object` or `byId` result.
fn symbol_entries_text(result: &serde_json::Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let entries = match list_rows(result).as_array() {
        Some(arr) => arr.clone(),
        None => vec![result.clone()],
    };
    for e in &entries {
        let kind = text_field(e, "kind", "?");
        let id = e.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let name = text_field(e, "name", "?");
        let pkg = text_field(e, "package", "?");
        if id > 0 && kind_has_numeric_id(&kind) {
            let _ = writeln!(out, "{kind} {id} \"{name}\" (package: {pkg})");
        } else {
            let _ = writeln!(out, "{kind} \"{name}\" (package: {pkg})");
        }

        if let Some(availability) = e
            .get("source_availability")
            .and_then(|value| value.as_str())
        {
            let _ = writeln!(
                out,
                "  source: {}",
                terminal_text(&availability.replace('_', " "))
            );
        }
        if let Some(reason) = e.get("partial_reason").and_then(|value| value.as_str()) {
            let _ = writeln!(out, "  partial: {}", terminal_text(reason));
        }

        if let Some(extends) = e.get("extends").and_then(|v| v.as_str()) {
            let _ = writeln!(out, "  extends: {}", terminal_text(extends));
        }
        if let Some(fields) = e.get("fields").and_then(|v| v.as_array()) {
            if !fields.is_empty() {
                let _ = writeln!(out, "  fields:");
                for f in fields {
                    let fname = text_field(f, "name", "?");
                    let ftype = text_field(f, "type_name", "?");
                    let fid = f.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let _ = writeln!(out, "    {fname}: {ftype} (id {fid})");
                }
            }
        }
        if let Some(methods) = e.get("methods").and_then(|v| v.as_array()) {
            if !methods.is_empty() {
                let _ = writeln!(out, "  methods:");
                for m in methods {
                    let mname = text_field(m, "name", "?");
                    let ret = text_field(m, "return_type", "void");
                    let is_local = m.get("is_local").and_then(|v| v.as_bool()).unwrap_or(false);
                    let scope = if is_local { " [local]" } else { "" };
                    let params = m
                        .get("parameters")
                        .and_then(|v| v.as_array())
                        .map(|ps| {
                            ps.iter()
                                .map(|p| {
                                    let pname = text_field(p, "name", "?");
                                    let ptype = text_field(p, "type_name", "?");
                                    let is_var =
                                        p.get("is_var").and_then(|v| v.as_bool()).unwrap_or(false);
                                    if is_var {
                                        format!("var {pname}: {ptype}")
                                    } else {
                                        format!("{pname}: {ptype}")
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_default();
                    let _ = writeln!(out, "    {mname}({params}): {ret}{scope}");
                }
            }
        }
        if let Some(values) = e.get("enum_values").and_then(|v| v.as_array()) {
            if !values.is_empty() {
                let _ = writeln!(out, "  values:");
                for v in values {
                    let ordinal = v.get("ordinal").and_then(|v| v.as_i64()).unwrap_or(0);
                    let vname = text_field(v, "name", "?");
                    let _ = writeln!(out, "    {ordinal} = {vname}");
                }
            }
        }
        let _ = writeln!(out);
    }
    out
}

/// Execute a daemon JSON-RPC request with the common connect/request/format lifecycle.
///
/// Connects to the daemon, sends `method` with `params`, then calls `format_fn` for
/// human-readable output (skipped when `json` is true). Returns `ExitCode::SUCCESS`
/// on success or `ExitCode::FAILURE` on connect/request error.
///
/// Commands with conditional exit codes, multi-step logic, early returns inside the
/// format branch, or non-standard timeouts should stay manual rather than use this helper.
pub fn run_command<F>(
    method: &str,
    params: Option<serde_json::Value>,
    json: bool,
    project_dir: Option<&str>,
    format_fn: F,
) -> ExitCode
where
    F: FnOnce(&serde_json::Value),
{
    run_command_with_exit(method, params, json, project_dir, format_fn, |_| {
        ExitCode::SUCCESS
    })
}

/// Execute a daemon request whose valid result can still represent a failed
/// quality gate (for example lint findings, failed tests, or an incomplete
/// analysis). The same result-derived exit code is used for human and JSON
/// output so `--json` cannot accidentally turn a failing gate green.
pub fn run_command_with_exit<F, G>(
    method: &str,
    params: Option<serde_json::Value>,
    json: bool,
    project_dir: Option<&str>,
    format_fn: F,
    exit_fn: G,
) -> ExitCode
where
    F: FnOnce(&serde_json::Value),
    G: FnOnce(&serde_json::Value) -> ExitCode,
{
    run_report(method, params, json, project_dir, format_fn, |_, result| {
        Ok(exit_fn(result))
    })
}

/// Every row is a finding, including rows outside the requested page.
pub(crate) fn array_findings_exit_code(result: &serde_json::Value) -> ExitCode {
    if result["total"].as_u64().is_some_and(|n| n > 0)
        || list_rows(result)
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// When a report has both blocking and advisory rows, the total alone
/// cannot determine the exit status. Reuse the displayed rows whenever they
/// settle it. For an inconclusive page, ask the same daemon for just the
/// deciding column, with the same scope and without changing user output.
pub(crate) fn run_classified_report(
    method: &str,
    column: &str,
    json: bool,
    format_fn: impl FnOnce(&serde_json::Value),
    exit_fn: impl Fn(&serde_json::Value) -> ExitCode,
) -> ExitCode {
    run_scoped_classified_report(method, None, column, json, format_fn, exit_fn)
}

pub(crate) fn run_scoped_classified_report(
    method: &str,
    scope: Option<serde_json::Value>,
    column: &str,
    json: bool,
    format_fn: impl FnOnce(&serde_json::Value),
    exit_fn: impl Fn(&serde_json::Value) -> ExitCode,
) -> ExitCode {
    run_report(
        method,
        scope.clone(),
        json,
        None,
        format_fn,
        |client, result| {
            let Some(total) = result["total"].as_u64() else {
                return Ok(exit_fn(result));
            };
            let rows = list_rows(result)
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if rows.iter().all(|row| row.get(column).is_some()) {
                let code = exit_fn(result);
                if rows.len() as u64 == total || code != ExitCode::SUCCESS {
                    return Ok(code);
                }
            }
            let mut params = scope.unwrap_or_default();
            params["fields"] = serde_json::json!([column]);
            params["limit"] = serde_json::json!(usize::MAX);
            params["offset"] = serde_json::json!(0);
            let full = request_checked(client, method, Some(params))?;
            Ok(exit_fn(&full))
        },
    )
}

fn run_report(
    method: &str,
    params: Option<serde_json::Value>,
    json: bool,
    project_dir: Option<&str>,
    format_fn: impl FnOnce(&serde_json::Value),
    verdict: impl FnOnce(&mut DaemonClient, &serde_json::Value) -> Result<ExitCode, String>,
) -> ExitCode {
    let mut client = match connect_local(project_dir) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    match request_checked(&mut client, method, params) {
        Ok(result) => {
            let exit_code = match verdict(&mut client, &result) {
                Ok(code) => code,
                Err(error) => return report_error(&error, json),
            };
            if json {
                print_json(&result);
            } else {
                // An empty page is different from an empty report. A formatter
                // receiving [] would incorrectly print "No ... found".
                if !(list_rows(&result).as_array().is_some_and(Vec::is_empty)
                    && result["total"].as_u64().is_some_and(|n| n > 0))
                {
                    format_fn(&result);
                }
                print_page_footer(&result);
            }
            exit_code
        }
        Err(e) => report_error(&e, json),
    }
}

/// Under `--limit`, the text formatters count the rows they were given, so
/// `Entry points (3 found)` hid 27,070 more. Say what the page is.
pub(crate) fn print_page_footer(result: &serde_json::Value) {
    let (Some(total), Some(returned)) = (
        result.get("total").and_then(serde_json::Value::as_u64),
        result.get("returned").and_then(serde_json::Value::as_u64),
    ) else {
        return;
    };
    let offset = result
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if returned == 0 {
        if total > 0 {
            println!(
                "No rows on this page ({total} total). Use --offset 0 and a positive --limit."
            );
        }
        return;
    }
    let end = offset.saturating_add(returned);
    let start = offset.saturating_add(1);
    if result["truncated"].as_bool() == Some(true) {
        println!("\n(showing {start} to {end} of {total}; --offset {end} for the next page)");
    } else if offset > 0 {
        println!("\n(showing {start} to {end} of {total})");
    }
}

/// The global `--limit`, `--offset`, `--fields` and `--scope` for this
/// process, set once by `cli::run`.
///
/// Held globally for the same reason as the request deadline: they apply to
/// every list-returning command and none of the ~80 command functions should
/// have to thread them through.
static PROJECTION_OVERRIDE: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();

/// Record the projection the caller asked for, as the params the daemon reads.
pub fn set_projection_override(
    limit: Option<usize>,
    offset: Option<usize>,
    fields: &[String],
    scope: Option<&str>,
) {
    let mut params = serde_json::Map::new();
    if let Some(limit) = limit {
        params.insert("limit".into(), serde_json::json!(limit));
    }
    if let Some(offset) = offset {
        params.insert("offset".into(), serde_json::json!(offset));
    }
    if !fields.is_empty() {
        params.insert("fields".into(), serde_json::json!(fields));
    }
    if let Some(scope) = scope {
        params.insert("scope".into(), serde_json::json!(scope));
    }
    if !params.is_empty() {
        let _ = PROJECTION_OVERRIDE.set(serde_json::Value::Object(params));
    }
}

/// Whether the caller passed the global `--scope`.
pub fn scope_requested() -> bool {
    PROJECTION_OVERRIDE
        .get()
        .is_some_and(|overrides| overrides.get("scope").is_some())
}

/// `--tenant` and `--purpose` as typed, for the requests that connect to a
/// Business Central cloud tenant.
static CALLER_TENANT: std::sync::OnceLock<al_bc::tenant_guard::Declaration> =
    std::sync::OnceLock::new();

/// Daemon methods that open a connection to Business Central. The daemon
/// refuses a cloud connection from any of them unless `cliTenant` matches the
/// launch configuration.
const CONNECTING_METHODS: [&str; 12] = [
    "downloadSymbols",
    "environmentVersion",
    "publish",
    "debug",
    "snapshot",
    "profiling",
    "tests.run",
    "tests.run_batch",
    "tests.run_auto",
    "tests.snapshot_capture",
    "tests.snapshot_replay",
    "authenticate",
];

/// Add `BC_ACCESS_TOKEN` (or `BC_TOKEN`) and `BC_USERNAME`/`BC_PASSWORD` from
/// this process's environment to the request. Nothing is added when none is set.
/// Invalid token variables stop the request, so the daemon does not spend its
/// own credentials in their place.
fn with_caller_credentials(
    method: &str,
    params: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    if !al_protocol::methods::CREDENTIAL_METHODS.contains(&method) {
        return Ok(params);
    }
    let credentials =
        al_bc::http_auth::Credentials::from_env().map_err(|error| error.to_string())?;
    Ok(attach_credentials(method, params, credentials))
}

fn attach_credentials(
    method: &str,
    mut params: Option<serde_json::Value>,
    credentials: Option<al_bc::http_auth::Credentials>,
) -> Option<serde_json::Value> {
    let Some(credentials) =
        credentials.filter(|_| al_protocol::methods::CREDENTIAL_METHODS.contains(&method))
    else {
        return params;
    };
    let target = params.get_or_insert_with(|| serde_json::json!({}));
    credentials.insert_into(target);
    params
}

pub fn set_caller_tenant(tenant: Option<String>, purpose: Option<String>) {
    let _ = CALLER_TENANT.set(al_bc::tenant_guard::Declaration { tenant, purpose });
}

/// The global `--tenant` and `--purpose` as typed, if the command line set them.
pub(crate) fn caller_declaration() -> Option<&'static al_bc::tenant_guard::Declaration> {
    CALLER_TENANT.get()
}

/// Add `cliTenant` and `cliPurpose` to a request that connects, and print the
/// tenant banner once before the first such request.
fn with_caller_tenant(
    method: &str,
    params: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    if !CONNECTING_METHODS.contains(&method) {
        return params;
    }
    let Some(declared) = CALLER_TENANT.get() else {
        return params;
    };
    static BANNER: std::sync::Once = std::sync::Once::new();
    BANNER.call_once(|| {
        if let Some(line) = declared
            .tenant
            .as_deref()
            .and_then(|tenant| al_bc::tenant_guard::banner_for(tenant, declared.purpose.as_deref()))
        {
            eprintln!("{}", terminal_text(&line));
        }
    });
    let mut merged = match params {
        Some(serde_json::Value::Object(object)) => object,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };
    if let Some(tenant) = &declared.tenant {
        merged.insert("cliTenant".into(), serde_json::json!(tenant));
    }
    if let Some(purpose) = &declared.purpose {
        merged.insert("cliPurpose".into(), serde_json::json!(purpose));
    }
    Some(serde_json::Value::Object(merged))
}

/// Add the process-wide projection to one request's params.
///
/// A command that sets one of these itself keeps its own value: `search`
/// passes a `limit` that is the search bound, not a page size.
fn with_projection(params: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let Some(serde_json::Value::Object(overrides)) = PROJECTION_OVERRIDE.get() else {
        return params;
    };
    let mut merged = match params {
        Some(serde_json::Value::Object(object)) => object,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };
    for (key, value) in overrides {
        merged.entry(key.clone()).or_insert_with(|| value.clone());
    }
    Some(serde_json::Value::Object(merged))
}

/// The rows of a list result, whether or not it came back projected.
///
/// A projected root-array method answers `{items, total, returned, offset,
/// truncated}` instead of a bare array, so the human formatters ask for the
/// rows through this rather than each knowing about the envelope. `--json`
/// prints the whole envelope, because `total` and `truncated` are the part an
/// agent needs.
pub fn list_rows(result: &serde_json::Value) -> &serde_json::Value {
    // Two envelopes wrap a list: projection (`--limit`/`--offset`) adds
    // `total`, and `--scope` adds `scope`. Unwrapping only the first made
    // `--scope workspace entrypoints` fail its own response check.
    match result.get("items") {
        Some(items)
            if items.is_array()
                && (result.get("total").is_some() || result.get("scope").is_some()) =>
        {
            items
        }
        _ => result,
    }
}

/// Daemon methods that answer from one file and never write it, and so accept
/// the file's `text` when the daemon refuses to open the path itself.
///
/// The list is `al_protocol::methods::TEXT_CAPABLE_METHODS`: the daemon
/// declares the same capability on each dispatch arm, and its tests hold the
/// two together.
const READ_ONLY_FILE_METHODS: &[&str] = al_protocol::methods::TEXT_CAPABLE_METHODS;

/// Whether a daemon error is the refusal to touch the path a request named.
///
/// `DaemonClient::request` flattens the JSON-RPC error to a string ending in
/// `(code N)`, so the code is matched in that form rather than re-parsed.
fn is_path_not_authorized(error: &str) -> bool {
    error.contains(&format!(
        "(code {})",
        al_protocol::jsonrpc::error_codes::PATH_NOT_AUTHORIZED
    ))
}

/// The path a request named, as `file` or as a `file://` URI.
fn requested_path(params: Option<&serde_json::Value>) -> Option<PathBuf> {
    let params = params?;
    if let Some(file) = params.get("file").and_then(|value| value.as_str()) {
        return Some(PathBuf::from(file));
    }
    let uri = params.get("uri").and_then(|value| value.as_str())?;
    url::Url::parse(uri).ok()?.to_file_path().ok()
}

/// The same request with the file's text attached, for a read-only method the
/// daemon refused to open the path for.
fn params_with_text(
    method: &str,
    params: Option<&serde_json::Value>,
    error: &str,
) -> Option<serde_json::Value> {
    if !READ_ONLY_FILE_METHODS.contains(&method) || !is_path_not_authorized(error) {
        return None;
    }
    if params.is_some_and(|params| params.get("text").is_some()) {
        // The text was already sent and still refused: nothing left to try.
        return None;
    }
    let path = requested_path(params)?;
    let text = std::fs::read_to_string(&path).ok()?;
    let mut retry = params?.clone();
    retry.as_object_mut()?.insert("text".into(), text.into());
    Some(retry)
}

/// Say so when `--limit`, `--offset` or `--fields` came back as a whole,
/// unpaged list: the daemon has no list target for the method, and the
/// flags used to be dropped without a word.
fn warn_if_not_projected(
    method: &str,
    sent: Option<&serde_json::Value>,
    result: &serde_json::Value,
) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let asked = sent.is_some_and(|params| {
        ["limit", "offset", "fields"]
            .iter()
            .any(|key| params.get(key).is_some())
    });
    if asked && result.is_array() && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "warning: --limit, --offset and --fields do not apply to `{}`; the whole result is shown",
            terminal_text(method)
        );
    }
}

/// Whether the request narrowed each row to a chosen set of keys.
fn asked_for_fields(params: Option<&serde_json::Value>) -> bool {
    params
        .and_then(|params| params.get("fields"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|fields| !fields.is_empty())
}

pub fn request_checked(
    client: &mut DaemonClient,
    method: &str,
    params: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let mut sent =
        with_caller_credentials(method, with_caller_tenant(method, with_projection(params)))?;
    // At most two passes: the second carries the text for a file the daemon
    // may not open, and `params_with_text` returns None once it is attached.
    loop {
        let result = client.request(method, sent.clone());
        let error = match result {
            Ok(result) => {
                // The contracts describe the method's own result shape, so
                // validate the rows rather than the projection envelope
                // wrapped around them. `--fields` removes the very keys they
                // check, and a caller who asked for a subset is not owed an
                // error for getting one.
                // snapshot show filters fields inside a record, without
                // removing keys from the command response.
                if method == "snapshot" || !asked_for_fields(sent.as_ref()) {
                    response_contract::validate(method, sent.as_ref(), list_rows(&result))?;
                }
                warn_if_not_projected(method, sent.as_ref(), &result);
                if let Some(absent) = result.get("absentFields").and_then(|v| v.as_array()) {
                    let names: Vec<String> = absent
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(terminal_text)
                        .collect();
                    eprintln!(
                        "note: no row has {}; those fields are left out",
                        names.join(", ")
                    );
                }
                return Ok(result);
            }
            Err(error) => error,
        };
        match params_with_text(method, sent.as_ref(), &error) {
            Some(retry) => sent = Some(retry),
            None => return Err(explain_path_refusal(&error)),
        }
    }
}

/// Say why a path was refused when the CLI cannot work around it.
///
/// The refusal reaches here from a method that rewrites its file and from one
/// that reads a path it takes in another parameter, so the hint holds for
/// both. The daemon's own message says when the method rewrites the file.
fn explain_path_refusal(error: &str) -> String {
    if is_path_not_authorized(error) {
        format!(
            "{error}\n\nHint: the daemon reads and writes only paths inside the project named \
             above. Run the command from the project that holds the path."
        )
    } else {
        error.to_string()
    }
}

pub fn print_lint_diag(file: Option<&str>, d: &serde_json::Value) {
    eprintln!("{}", lint_diag_line(file, d));
}

/// The line `print_lint_diag` writes for one diagnostic.
fn lint_diag_line(file: Option<&str>, d: &serde_json::Value) -> String {
    let code = text_field(d, "code", "?");
    let msg = text_field(d, "message", "?");
    let sev = text_field(d, "severity", "?");
    let line = d.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
    let col = d.get("column").and_then(|v| v.as_u64()).unwrap_or(0);
    let prefix = terminal_text(file.unwrap_or("?"));
    format!("{prefix}:{line}:{col}: {sev} [{code}] {msg}")
}

#[cfg(test)]
mod count_text_tests {
    use super::count_text;

    #[test]
    fn one_is_singular_and_every_other_count_is_plural() {
        assert_eq!(count_text(1, "subscriber"), "1 subscriber");
        assert_eq!(count_text(0, "subscriber"), "0 subscribers");
        assert_eq!(count_text(2, "subscriber"), "2 subscribers");
    }
}

#[cfg(test)]
mod lint_target_tests {
    use super::resolve_lint_targets;

    #[test]
    fn no_files_resolves_to_empty() {
        assert!(resolve_lint_targets(&[]).is_empty());
    }

    #[test]
    fn single_file_passes_through_unchanged() {
        let targets = resolve_lint_targets(&["A.al".to_string()]);
        assert_eq!(targets, vec!["A.al".to_string()]);
    }

    #[test]
    fn multiple_nonexistent_paths_are_treated_as_separate_files() {
        // Neither "A.al" nor "A.al B.al" exists on disk, so two argv entries
        // must resolve to two separate lint targets — the regression this
        // guards: `al-explorer lint A.al B.al` used to silently become the
        // single bogus path "A.al B.al".
        let targets = resolve_lint_targets(&["A.al".to_string(), "B.al".to_string()]);
        assert_eq!(targets, vec!["A.al".to_string(), "B.al".to_string()]);
    }

    #[test]
    fn multiple_args_reconstruct_one_path_containing_a_space_when_it_exists() {
        // Zed's $ZED_FILE splitting produces multiple argv entries for a
        // single path containing a literal space; when the joined
        // reconstruction actually exists on disk, treat it as one file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("My File.al");
        std::fs::write(&path, "codeunit 1 X {}").unwrap();
        let parts: Vec<String> = path
            .to_string_lossy()
            .split(' ')
            .map(str::to_string)
            .collect();
        assert!(parts.len() >= 2, "fixture path must contain a space");

        let targets = resolve_lint_targets(&parts);
        assert_eq!(targets, vec![path.to_string_lossy().into_owned()]);
    }
}

#[cfg(test)]
mod credential_params_tests {
    use super::attach_credentials;
    use al_bc::http_auth::Credentials;

    fn token() -> Option<Credentials> {
        Some(Credentials {
            access_token: Some("tok".into()),
            basic: None,
        })
    }

    #[test]
    fn spending_methods_carry_the_credentials_and_others_do_not() {
        for method in [
            "publish",
            "debug",
            "snapshot",
            "profiling",
            "tests.run_auto",
            "downloadSymbols",
            "environmentVersion",
        ] {
            let sent = attach_credentials(method, Some(serde_json::json!({"a": 1})), token());
            assert_eq!(
                sent.unwrap()["credentials"]["accessToken"],
                "tok",
                "{method}"
            );
        }
        let sent = attach_credentials("hover", Some(serde_json::json!({"a": 1})), token());
        assert!(sent.unwrap().get("credentials").is_none());
        let sent = attach_credentials("publish", None, token());
        assert_eq!(sent.unwrap()["credentials"]["accessToken"], "tok");
        assert_eq!(attach_credentials("publish", None, None), None);
    }
}

#[cfg(test)]
mod path_refusal_tests {
    use super::explain_path_refusal;

    /// `eventSource`, `packageDiff`, the snapshot readers and the XLIFF
    /// readers answer a path outside the project with the same code as the
    /// methods that rewrite their file, so the hint has to hold for a reader.
    #[test]
    fn the_path_refusal_hint_holds_for_a_method_that_only_reads_the_path() {
        let error = format!(
            "eventSource: 'file' path '/elsewhere/Foo.al' is outside the project at '/project' \
             (code {})",
            al_protocol::jsonrpc::error_codes::PATH_NOT_AUTHORIZED
        );
        let explained = explain_path_refusal(&error);
        assert!(explained.starts_with(&error), "{explained}");
        assert!(explained.contains("Hint:"), "{explained}");
        assert!(
            !explained.contains("rewrites"),
            "a reader was told it rewrites the file: {explained}"
        );
    }
}

#[cfg(test)]
mod path_tests {
    use super::absolutize_path;
    use super::response_contract::validate;

    #[test]
    fn collect_al_files_skips_hidden_directories_but_includes_hidden_files() {
        let root = tempfile::tempdir().unwrap();
        let hidden = root.path().join(".old");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join("Nested.al"), "").unwrap();
        let source = root.path().join(".Included.al");
        std::fs::write(&source, "").unwrap();
        assert_eq!(
            super::collect_al_files(root.path()).unwrap(),
            std::slice::from_ref(&source)
        );

        let visible = root.path().join("old");
        std::fs::rename(hidden, &visible).unwrap();
        assert_eq!(
            super::collect_al_files(root.path()).unwrap(),
            [source, visible.join("Nested.al")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_al_files_skips_hidden_directories_before_unicode_validation() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        let hidden_name = OsStr::from_bytes(b".\xfeold");
        let visible_name = OsStr::from_bytes(b"\xfeold");
        let hidden = root.path().join(hidden_name);
        let visible = root.path().join(visible_name);
        let error = format!(
            "source directory has a non-Unicode name: {}",
            visible.display()
        );
        assert!(!super::should_visit_source_directory(hidden_name, &hidden).unwrap());
        assert_eq!(
            super::should_visit_source_directory(visible_name, &visible).unwrap_err(),
            error
        );

        // Some filesystems (including APFS) reject these bytes before traversal.
        // Try each name independently so one rejection cannot hide the other.
        for path in [&hidden, &visible] {
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => continue,
                Err(e) => panic!("Cannot create {}: {e}", path.display()),
            }
            std::fs::write(path.join("Nested.al"), "").unwrap();
            let files = super::collect_al_files(root.path());
            if path == &hidden {
                assert!(files.unwrap().is_empty());
            } else {
                assert_eq!(files.unwrap_err(), error);
            }
        }
    }

    #[test]
    fn absolutize_path_passes_through_absolute_paths() {
        let abs = std::env::current_dir().expect("current_dir is required for this test");
        let abs = abs.to_string_lossy();
        assert_eq!(absolutize_path(&abs).unwrap(), abs);
    }

    #[test]
    fn absolutize_path_resolves_relative_paths_against_cwd() {
        // Positive: relative paths must come out absolute.
        let cwd = std::env::current_dir().expect("current_dir is required for this test");
        let resolved = absolutize_path("MyApp").unwrap();
        assert!(
            std::path::Path::new(&resolved).is_absolute(),
            "expected absolute, got {resolved}"
        );
        assert!(resolved.starts_with(&cwd.to_string_lossy().to_string()));
        assert!(resolved.ends_with("MyApp"));
    }

    #[test]
    fn absolutize_path_does_not_require_target_to_exist() {
        // Negative: must NOT depend on filesystem state (canonicalize would
        // fail on `trace.alcpuprofile` before the file is captured).
        let resolved = absolutize_path("nonexistent.alcpuprofile").unwrap();
        assert!(std::path::Path::new(&resolved).is_absolute());
        assert!(!std::path::Path::new(&resolved).exists());
    }

    #[test]
    fn list_rows_unwraps_both_the_projection_and_the_scope_envelope() {
        let rows = serde_json::json!([{ "name": "A" }]);
        for envelope in [
            serde_json::json!({ "items": rows, "total": 1 }),
            serde_json::json!({ "items": rows, "scope": "workspace", "outOfScopeCount": 3 }),
        ] {
            assert_eq!(super::list_rows(&envelope), &rows, "{envelope}");
        }
        let object = serde_json::json!({ "items": 4, "scope": "x" });
        assert_eq!(super::list_rows(&object), &object);
    }

    #[test]
    fn command_response_contract_rejects_clean_looking_wrong_shapes() {
        for (method, value) in [
            ("obsolete", serde_json::json!({})),
            ("insightStats", serde_json::json!({})),
            (
                "tests.coverage",
                serde_json::json!({ "coverage": [], "untested": null }),
            ),
            (
                "permissions.audit",
                serde_json::json!({
                    "coverage": [],
                    "overBroad": [],
                    "overGrantedRights": null
                }),
            ),
        ] {
            assert!(
                validate(method, None, &value).is_err(),
                "{method} must reject {value}"
            );
        }
    }

    #[test]
    fn every_run_command_method_has_a_response_contract() {
        let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cli/commands");
        let mut methods = std::collections::BTreeSet::new();
        for path in super::collect_al_files_for_extension(&source_root, "rs").unwrap() {
            let source = std::fs::read_to_string(&path).unwrap();
            for (offset, _) in source.match_indices("run_command") {
                let after_name = &source[offset + "run_command".len()..];
                let Some(after_open) = after_name.trim_start().strip_prefix('(') else {
                    continue;
                };
                let Some(after_quote) = after_open.trim_start().strip_prefix('"') else {
                    continue;
                };
                if let Some((method, _)) = after_quote.split_once('"') {
                    methods.insert(method.to_string());
                }
            }
        }
        assert!(!methods.is_empty());
        for method in methods {
            let probe = match method.as_str() {
                "entrypoints"
                | "obsolete"
                | "obsoleteUsages"
                | "audit.dataClassification"
                | "breaking"
                | "arch.lint"
                | "nativeCheck"
                | "upgrade"
                | "object"
                | "byId"
                | "sqlPatterns"
                | "rules"
                | "errorCodes"
                | "builtinTypes"
                | "tests.discover" => serde_json::json!([]),
                "insightStats" => serde_json::json!({"nodes": 0, "edges": 0}),
                "packageDiff" => serde_json::json!({
                    "totalChanges": 0,
                    "breakingChanges": 0,
                    "affectingWorkspace": 0,
                    "changes": []
                }),
                "freeIds" => serde_json::json!({"mode": "summary", "usedCount": 0}),
                "xlf.refresh" => {
                    serde_json::json!({
                        "added": [],
                        "changed": [],
                        "removed": [],
                        "preserved": 0
                    })
                }
                "xlf.untranslated" => serde_json::json!({"count": 0, "untranslated": []}),
                "xlf.suggest" => serde_json::json!({"count": 0, "suggestions": []}),
                "tests.affected" => serde_json::json!({"affected": []}),
                "tests.classify" => serde_json::json!({"classifications": []}),
                "tests.coverage" => serde_json::json!({"coverage": [], "untested": []}),
                "permissions.audit" => serde_json::json!({
                    "coverage": [],
                    "overBroad": [],
                    "overGrantedRights": [],
                    "parseIssues": []
                }),
                "deps" => serde_json::json!({"project": {}, "explicit": [], "all": []}),
                "diag" => serde_json::json!({}),
                "xlf.generate" => serde_json::json!({"path": null, "units": 0}),
                // Contracts that need the request's parameters or a richer
                // result than an empty one are exercised by the null probe:
                // it must fail on the contract, not for want of one.
                _ => {
                    if let Err(error) = validate(&method, None, &serde_json::Value::Null) {
                        assert!(
                            !error.contains("no manual response contract is registered"),
                            "{method} has no response contract"
                        );
                    }
                    continue;
                }
            };
            validate(&method, None, &probe).unwrap_or_else(|error| panic!("{method}: {error}"));
        }
    }

    #[test]
    fn daemon_requests_cannot_bypass_the_checked_boundary() {
        // This used to scan only `src/cli/commands`, which allowed the TUI to
        // call DaemonClient directly and silently interpret malformed payloads
        // as empty results. Enforce one checked JSON-RPC boundary for the whole
        // al-explorer crate.
        let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut direct_requests = Vec::new();
        let request_needle = ["client", ".request("].concat();
        for path in super::collect_al_files_for_extension(&source_root, "rs").unwrap() {
            let source = std::fs::read_to_string(&path).unwrap();
            for (line_index, line) in source.lines().enumerate() {
                if line.contains(&request_needle) {
                    direct_requests.push((path.clone(), line_index + 1, line.to_string()));
                }
            }
        }
        assert_eq!(
            direct_requests.len(),
            1,
            "every daemon request must pass through request_checked: {direct_requests:#?}"
        );
        let (path, _, line) = &direct_requests[0];
        assert!(path.ends_with("mod.rs"), "{path:?}");
        assert!(
            line.contains(&format!("let result = {request_needle}")),
            "{line}"
        );
    }

    #[test]
    fn every_literal_checked_request_has_a_registered_contract() {
        let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cli/commands");
        let mut methods = std::collections::BTreeSet::new();
        for path in super::collect_al_files_for_extension(&source_root, "rs").unwrap() {
            let source = std::fs::read_to_string(&path).unwrap();
            for (offset, _) in source.match_indices("request_checked") {
                let after_name = &source[offset + "request_checked".len()..];
                let Some(after_open) = after_name.trim_start().strip_prefix('(') else {
                    continue;
                };
                let Some(after_client) = after_open.trim_start().strip_prefix("&mut client") else {
                    continue;
                };
                let Some(after_comma) = after_client.trim_start().strip_prefix(',') else {
                    continue;
                };
                let Some(after_quote) = after_comma.trim_start().strip_prefix('"') else {
                    continue;
                };
                if let Some((method, _)) = after_quote.split_once('"') {
                    methods.insert(method.to_string());
                }
            }
        }
        assert!(methods.len() > 40, "unexpectedly few methods: {methods:#?}");
        for method in methods {
            // Some contracts accept null (`definition` finding nothing);
            // what must not happen is a method with no contract at all.
            if let Err(error) = validate(&method, None, &serde_json::Value::Null) {
                assert!(
                    !error.contains("no manual response contract is registered"),
                    "{method} bypasses response validation"
                );
            }
        }

        // The two generic query helpers receive these method names dynamically.
        for method in [
            "hover",
            "definition",
            "typeDefinition",
            "declaration",
            "implementation",
            "references",
            "signatureHelp",
            "completions",
            "documentSymbols",
            "foldingRanges",
            "semanticTokens",
            "search",
            "object",
            "location",
            "events",
            "trace",
            "impact",
            "tests.discover",
            "tests.last_results",
            "tests.run_batch",
            "tests.run_auto",
        ] {
            // Some contracts accept null (`definition` finding nothing);
            // what must not happen is a method with no contract at all.
            if let Err(error) = validate(method, None, &serde_json::Value::Null) {
                assert!(
                    !error.contains("no manual response contract is registered"),
                    "{method} has no response contract"
                );
            }
        }
    }
}

#[cfg(test)]
mod connection_and_timeout_tests {
    use std::time::Duration;

    use clap::Parser;

    use super::{CONNECTING_METHODS, effective_timeout};
    use crate::cli::{Cli, Commands, ProfileCommands};

    #[test]
    fn effective_timeout_prefers_the_override() {
        let default = Duration::from_secs(600);
        assert_eq!(
            effective_timeout(Some(Duration::from_secs(1)), default),
            Duration::from_secs(1)
        );
        assert_eq!(effective_timeout(None, default), default);
    }

    #[test]
    fn connecting_methods_are_the_credential_methods_plus_authenticate() {
        let mut connecting = CONNECTING_METHODS.to_vec();
        connecting.sort_unstable();
        let mut expected = al_protocol::methods::CREDENTIAL_METHODS.to_vec();
        expected.push("authenticate");
        expected.sort_unstable();
        assert_eq!(connecting, expected);
    }

    #[test]
    fn profile_status_and_stop_accept_allow_production() {
        let status =
            Cli::try_parse_from(["al-explorer", "profile", "status", "--allow-production"])
                .expect("profile status accepts --allow-production");
        assert!(matches!(
            status.command,
            Commands::Profile {
                subcmd: ProfileCommands::Status {
                    allow_production: true,
                    ..
                }
            }
        ));
        let stop = Cli::try_parse_from(["al-explorer", "profile", "stop", "--allow-production"])
            .expect("profile stop accepts --allow-production");
        assert!(matches!(
            stop.command,
            Commands::Profile {
                subcmd: ProfileCommands::Stop {
                    allow_production: true,
                    ..
                }
            }
        ));
    }
}

#[cfg(test)]
mod subcommand_exit_code_tests {
    use std::process::ExitCode;

    use super::build::xlf_generated_path;
    use super::insight::dead_code_exit_code;
    use super::lsp::env::doctor_exit_code;
    use super::lsp::project::any_tenant_authenticated;
    use super::lsp::refactor::captured_test_failures;

    fn is_success(code: ExitCode) -> bool {
        format!("{code:?}") == format!("{:?}", ExitCode::SUCCESS)
    }

    /// `Docs/reference/cli-commands.md` says exit 0 means the gate passed, and
    /// that a non-empty report is not silently treated as success. One row per
    /// command that can report a failed gate through a *valid* response, which
    /// is the case `report_error` does not cover.
    #[test]
    fn a_failed_gate_never_exits_zero() {
        // (command, the passing response reads as success, the failing one does)
        let rows: Vec<(&str, bool, bool)> = vec![
            (
                "dead-code",
                is_success(dead_code_exit_code(&serde_json::json!([]))),
                // Every finding is medium confidence, which is what
                // al-analysis emits for an unreferenced object.
                is_success(dead_code_exit_code(
                    &serde_json::json!([{ "n": "Unused", "confidence": "Medium" }]),
                )),
            ),
            (
                "dead-code, low and medium confidence",
                // Low confidence findings alone pass the gate.
                is_success(dead_code_exit_code(&serde_json::json!([
                    { "n": "Reflected", "confidence": "Low" },
                    { "n": "Subscriber", "confidence": "low" },
                ]))),
                // One medium finding among low ones fails it.
                is_success(dead_code_exit_code(&serde_json::json!([
                    { "n": "Reflected", "confidence": "Low" },
                    { "n": "Unused", "confidence": "Medium" },
                ]))),
            ),
            (
                "dead-code, no confidence field",
                is_success(dead_code_exit_code(&serde_json::json!([]))),
                // A finding without confidence counts as high.
                is_success(dead_code_exit_code(&serde_json::json!([{ "n": "Unused" }]))),
            ),
            (
                "setup",
                is_success(doctor_exit_code(&serde_json::json!({
                    "altoolInstalled": true,
                    "dotnetVersion": "8.0.100",
                    "project": {},
                    "indexedSymbols": 10,
                    "workspaceFiles": 3,
                }))),
                is_success(doctor_exit_code(&serde_json::json!({
                    "altoolInstalled": false,
                    "dotnetVersion": serde_json::Value::Null,
                    "project": {},
                }))),
            ),
            (
                "authenticate status",
                any_tenant_authenticated(&serde_json::json!({
                    "tenants": [{ "tenant": "contoso", "authenticated": true, "expired": false }]
                })),
                any_tenant_authenticated(&serde_json::json!({
                    "tenants": [
                        { "tenant": "contoso", "authenticated": false, "expired": true },
                        { "tenant": "fabrikam", "authenticated": true, "expired": true },
                    ]
                })),
            ),
            (
                "xlf generate",
                xlf_generated_path(&serde_json::json!({ "path": "Translations/App.g.xlf" }))
                    .is_some(),
                xlf_generated_path(&serde_json::json!({ "path": serde_json::Value::Null }))
                    .is_some(),
            ),
            (
                "test-snapshot capture",
                captured_test_failures(&serde_json::json!({ "testResult": { "failed": 0 } })) == 0,
                captured_test_failures(&serde_json::json!({ "testResult": { "failed": 2 } })) == 0,
            ),
        ];

        for (command, passing_is_zero, failing_is_zero) in rows {
            assert!(
                passing_is_zero,
                "{command} must exit 0 when the gate passes"
            );
            assert!(
                !failing_is_zero,
                "{command} must not exit 0 when the gate fails"
            );
        }
    }
}

#[cfg(test)]
mod terminal_text_tests {
    use super::{error_text, json_text, lint_diag_line, symbol_entries_text, terminal_lines};

    const CRAFTED_NAME: &str = "Bad\u{1b}[31m Name\u{1b}[0m";
    const ESCAPED_NAME: &str = r"Bad\u{1b}[31m Name\u{1b}[0m";

    fn assert_no_raw_control(text: &str) {
        assert!(
            !text
                .chars()
                .any(|ch| ch.is_control() && ch != '\n' && ch != '\t'),
            "a control character reached the terminal text: {text:?}"
        );
    }

    #[test]
    fn an_object_name_with_an_escape_sequence_prints_escaped_in_text_and_as_json_escapes_in_json() {
        let result = serde_json::json!({
            "kind": "Codeunit",
            "id": 50150,
            "name": CRAFTED_NAME,
            "package": "Pub\u{1b}]0;pwned\u{7}lisher",
            "extends": CRAFTED_NAME,
            "fields": [{"name": CRAFTED_NAME, "type_name": "Code[20]", "id": 1}],
            "methods": [{
                "name": CRAFTED_NAME,
                "return_type": "Text",
                "parameters": [{"name": CRAFTED_NAME, "type_name": "Integer"}]
            }],
            "enum_values": [{"ordinal": 0, "name": CRAFTED_NAME}]
        });

        let text = symbol_entries_text(&result);
        assert_no_raw_control(&text);
        assert!(
            text.contains(&format!("Codeunit 50150 \"{ESCAPED_NAME}\"")),
            "got: {text}"
        );
        assert!(
            text.contains(r"Pub\u{1b}]0;pwned\u{7}lisher"),
            "got: {text}"
        );

        let json = json_text(&result).unwrap();
        assert!(json.contains(r"Bad\u001b[31m Name\u001b[0m"), "got: {json}");
    }

    #[test]
    fn a_daemon_error_quoting_a_name_prints_it_escaped_and_keeps_its_hint_on_its_own_line() {
        let message = format!(
            "impact: no object named 'Bad Nam' is loaded. Closest names in the index: \
             {CRAFTED_NAME}.\r\n\nHint: run it from the project directory."
        );
        let text = error_text(&message);
        assert_no_raw_control(&text);
        assert!(text.contains(ESCAPED_NAME), "got: {text}");
        assert!(text.contains(r".\r"), "got: {text}");
        assert!(
            text.ends_with("\n\nHint: run it from the project directory."),
            "got: {text}"
        );
    }

    #[test]
    fn a_lint_message_quoting_a_name_prints_it_escaped() {
        let diagnostic = serde_json::json!({
            "code": "AL0001",
            "message": format!("Object name '{CRAFTED_NAME}' is too long"),
            "severity": "warning",
            "line": 3,
            "column": 1
        });
        let line = lint_diag_line(Some("src/Bad\u{1b}[2J.al"), &diagnostic);
        assert_no_raw_control(&line);
        assert!(line.contains(ESCAPED_NAME), "got: {line}");
        assert!(line.starts_with(r"src/Bad\u{1b}[2J.al:3:1"), "got: {line}");
    }

    #[test]
    fn multi_line_text_keeps_its_line_breaks_and_tabs_and_escapes_other_controls() {
        let text = terminal_lines("digraph {\r\n\t\"Bad\u{1b}]0;pwned\u{7}\";\n\u{1b}[2J}");
        assert_eq!(
            text,
            "digraph {\r\n\t\"Bad\\u{1b}]0;pwned\\u{7}\";\n\\u{1b}[2J}"
        );
    }
}
