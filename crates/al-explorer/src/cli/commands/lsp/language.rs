//! Per-file language operations: lint, format, hover, definition/references/signature/completions, document symbols/folding/tokens, and rename.

use std::fmt::Write as _;
use std::process::ExitCode;

use super::workspace_edit::apply_rename;
use crate::cli::commands::*;

/// A single file keeps its diagnostics-only response. Several arguments
/// share one connection and produce one array in the directory response
/// format, with an error row for a path that could not be linted.
pub fn cmd_lint(files: &[String], json: bool) -> ExitCode {
    let mut client = None;
    let mut rows = Vec::new();
    let mut overall = ExitCode::SUCCESS;
    let multiple = files.len() > 1;
    // With --all there is one project request and no positional file.
    for index in 0..files.len().max(1) {
        let file = files.get(index).map(String::as_str);
        let (result, many, count) = match lint_input(&mut client, file) {
            Ok(reply) => reply,
            Err(error) if multiple => {
                overall = ExitCode::FAILURE;
                if json {
                    rows.push(serde_json::json!({ "file": file, "error": error }));
                } else {
                    let _ = report_error(&error, false);
                }
                continue;
            }
            Err(error) => return report_error(&error, json),
        };
        if count > 0 {
            overall = ExitCode::FAILURE;
        }
        if !json {
            print_lint_result(file, &result, many, count);
        } else if !multiple {
            print_json(&result);
        } else if many {
            if let serde_json::Value::Array(files) = result {
                rows.extend(files);
            }
        } else {
            let mut row = serde_json::json!({ "file": file });
            row["diagnostics"] = result;
            rows.push(row);
        }
    }
    if json && multiple {
        print_json(&rows);
    }
    overall
}

fn lint_input(
    client: &mut Option<DaemonClient>,
    file: Option<&str>,
) -> Result<(serde_json::Value, bool, usize), String> {
    let (params, many) = match file {
        None => (serde_json::json!({ "all": true }), true),
        Some(path) => {
            let uri = file_to_uri(path)?;
            let directory = std::path::Path::new(path).is_dir();
            let key = if directory { "directory" } else { "uri" };
            (serde_json::json!({ key: uri }), directory)
        }
    };
    // Do not start a daemon just to report a bad path.
    let client = match client {
        Some(client) => client,
        None => client.insert(connect_local(None)?),
    };
    let result = request_checked(client, "lint", Some(params))?;
    let count = lint_diagnostic_count(&result, many)?;
    Ok((result, many, count))
}

fn print_lint_result(file: Option<&str>, result: &serde_json::Value, many: bool, count: usize) {
    let rows = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if many {
        for row in rows {
            let name = row["file"].as_str().unwrap_or("?");
            for diagnostic in row["diagnostics"].as_array().into_iter().flatten() {
                print_lint_diag(Some(name), diagnostic);
            }
        }
        eprintln!("\n{count} diagnostics across {} files", rows.len());
    } else if rows.is_empty() {
        eprintln!("No issues found");
    } else {
        for diagnostic in rows {
            print_lint_diag(file, diagnostic);
        }
        eprintln!("\n{}", count_text(count, "diagnostic"));
    }
}

fn lint_diagnostic_count(result: &serde_json::Value, many: bool) -> Result<usize, String> {
    let files_or_diagnostics = result
        .as_array()
        .ok_or_else(|| "validated lint response was not an array".to_string())?;
    if !many {
        return Ok(files_or_diagnostics.len());
    }
    files_or_diagnostics
        .iter()
        .enumerate()
        .try_fold(0usize, |total, (index, file)| {
            let diagnostics = file
                .get("diagnostics")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    format!("validated lint response file {index} has no diagnostics array")
                })?;
            Ok(total + diagnostics.len())
        })
}

/// A command that rewrites one file names its project-wide form when it gets a
/// directory.
pub(super) fn refuse_directory(command: &str, path: &str) -> Result<(), String> {
    if std::path::Path::new(path).is_dir() {
        return Err(format!(
            "'{path}' is a directory. `{command}` takes one file, or --all for the whole project"
        ));
    }
    Ok(())
}

pub fn cmd_format(file: Option<&str>, check: bool, stdin: bool, all: bool, json: bool) -> ExitCode {
    if stdin {
        return cmd_format_stdin(check, json);
    }
    if all {
        return cmd_format_all(check, json);
    }

    let Some(file) = file else {
        return report_error("No file specified. Use --stdin or --all.", json);
    };
    if let Err(error) = refuse_directory("format", file) {
        return report_error(&error, json);
    }

    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    let params = serde_json::json!({ "check": check, "uri": uri });
    match request_checked(&mut client, "format", Some(params)) {
        Ok(result) => {
            let changed = result
                .get("changed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let file = terminal_text(file);
            if json {
                print_json(&result);
            } else if check {
                if changed {
                    eprintln!("{file}: would reformat");
                } else {
                    eprintln!("{file}: already formatted");
                }
            } else if changed {
                eprintln!("{file}: formatted");
            } else {
                eprintln!("{file}: already formatted");
            }
            if check && changed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => report_error(&e, json),
    }
}

fn cmd_format_stdin(check: bool, json: bool) -> ExitCode {
    use std::io::Read;
    let mut content = String::new();
    if std::io::stdin().read_to_string(&mut content).is_err() {
        return report_error("Failed to read from stdin", json);
    }
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let params = serde_json::json!({ "content": content, "check": check });
    match request_checked(&mut client, "format", Some(params)) {
        Ok(result) => {
            if check {
                let changed = result
                    .get("changed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if json {
                    print_json(&serde_json::json!({ "changed": changed }));
                }
                if changed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            } else {
                let formatted = result
                    .get("formatted")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if json {
                    print_json(&serde_json::json!({ "formatted": formatted }));
                } else {
                    print!("{formatted}");
                }
                ExitCode::SUCCESS
            }
        }
        Err(e) => report_error(&e, json),
    }
}

fn cmd_format_all(check: bool, json: bool) -> ExitCode {
    let root = match task_project_root() {
        Ok(root) => root,
        Err(error) => return report_error(&error, json),
    };
    // Resolve the project before walking it, including when the task was
    // launched from a source folder or from above a single app.
    let mut client = match connect_root(root.clone()) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let al_files = match collect_al_files(&root) {
        Ok(files) => files,
        Err(error) => return report_error(&error, json),
    };
    let mut changed_count = 0;
    let mut error_count = 0;
    let mut total = 0;
    for path in &al_files {
        total += 1;
        let uri = match url::Url::from_file_path(path) {
            Ok(uri) => uri.to_string(),
            Err(()) => {
                error_count += 1;
                eprintln!(
                    "Error formatting {}: path cannot be represented as a file URI",
                    terminal_text(&path.display().to_string())
                );
                continue;
            }
        };
        let params = serde_json::json!({ "uri": uri, "check": check });
        match request_checked(&mut client, "format", Some(params)) {
            Ok(result) => {
                let changed = result
                    .get("changed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if changed {
                    changed_count += 1;
                    if !json {
                        let display = terminal_text(
                            &path
                                .strip_prefix(&root)
                                .unwrap_or(path)
                                .display()
                                .to_string(),
                        );
                        if check {
                            eprintln!("  would reformat: {display}");
                        } else {
                            eprintln!("  formatted: {display}");
                        }
                    }
                }
            }
            Err(e) => {
                error_count += 1;
                eprintln!(
                    "Error formatting {}: {}",
                    terminal_text(&path.display().to_string()),
                    terminal_text(&e)
                );
            }
        }
    }
    if json {
        print_json(&serde_json::json!({
            "total": total,
            "changed": changed_count,
            "errors": error_count,
            "check": check
        }));
    } else {
        eprintln!(
            "\n{total} files, {changed_count} {}{}",
            if check { "would change" } else { "formatted" },
            if error_count > 0 {
                format!(", {error_count} error(s)")
            } else {
                String::new()
            }
        );
    }
    if (check && changed_count > 0) || error_count > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

pub fn cmd_hover(file: &str, line: u32, col: u32, json: bool) -> ExitCode {
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    let params = serde_json::json!({
        "uri": uri,
        "line": line.saturating_sub(1),
        "character": col.saturating_sub(1),
    });
    match request_checked(&mut client, "hover", Some(params)) {
        Ok(result) => {
            if result.is_null() {
                if json {
                    print_json(&serde_json::json!(null));
                } else {
                    eprintln!("No symbol at {}:{line}:{col}", terminal_text(file));
                }
            } else if json {
                print_json(&result);
            } else {
                let contents = result
                    .get("contents")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let display = contents
                    .replace("```al\n", "")
                    .replace("```\n", "")
                    .replace("```", "")
                    .replace("*(", "(")
                    .replace(")*", ")");
                println!("{}", terminal_lines(display.trim()));
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

pub fn cmd_position_query(method: &str, file: &str, line: u32, col: u32, json: bool) -> ExitCode {
    cmd_position_query_with_package(method, file, line, col, json, None)
}

pub fn cmd_position_query_with_package(
    method: &str,
    file: &str,
    line: u32,
    col: u32,
    json: bool,
    package: Option<&str>,
) -> ExitCode {
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    let mut params = serde_json::json!({
        "uri": uri,
        "line": line.saturating_sub(1),
        "character": col.saturating_sub(1),
    });
    if let Some(package) = package {
        params["includePackage"] = serde_json::json!(package);
    }
    match request_checked(&mut client, method, Some(params)) {
        Ok(result) => {
            if json {
                print_json(&result);
            } else if result.is_null() {
                eprintln!("No results at {}:{line}:{col}", terminal_text(file));
            } else {
                print_position_query_human(method, &result);
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

fn print_position_query_human(method: &str, result: &serde_json::Value) {
    /// Extract `file:line:col` from an LSP Location object.
    fn location_line(loc: &serde_json::Value) -> Option<String> {
        let uri = loc.get("uri").and_then(|v| v.as_str())?;
        let path = terminal_text(
            &url::Url::parse(uri)
                .ok()
                .and_then(|u| u.to_file_path().ok())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| uri.to_string()),
        );
        let line = loc
            .get("range")
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(|v| v.as_u64())
            .map(|l| l + 1) // convert 0-based to 1-based
            .unwrap_or(0);
        let col = loc
            .get("range")
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("character"))
            .and_then(|v| v.as_u64())
            .map(|c| c + 1)
            .unwrap_or(0);
        Some(format!("{path}:{line}:{col}"))
    }

    match method {
        "definition" | "typeDefinition" | "declaration" | "implementation" => {
            if let Some(locations) = list_rows(result).as_array() {
                for loc in locations {
                    if let Some(s) = location_line(loc) {
                        println!("{s}");
                    }
                }
            } else if let Some(s) = location_line(result) {
                println!("{s}");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(result).unwrap_or_default()
                );
            }
        }
        "references" => {
            if let Some(locations) = list_rows(result).as_array() {
                for loc in locations {
                    if let Some(s) = location_line(loc) {
                        println!("{s}");
                    }
                }
                eprintln!("\n{} reference(s)", locations.len());
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(result).unwrap_or_default()
                );
            }
        }
        "completions" => {
            let items = list_rows(result)
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for item in items {
                let label = text_field(item, "label", "?");
                let detail = text_field(item, "detail", "");
                if detail.is_empty() {
                    println!("{label}");
                } else {
                    println!("{label}  {detail}");
                }
            }
            eprintln!("\n{} completion(s)", items.len());
        }
        "signatureHelp" => print_signature_help(result),
        _ => {
            println!("Result:");
            println!(
                "{}",
                serde_json::to_string_pretty(result).unwrap_or_default()
            );
        }
    }
    print_page_footer(result);
}

/// Each signature on its own line, the active one marked and its active
/// parameter in brackets: `> SetTier(var Cust: Record Customer; [Tier: Code[10]])`.
fn print_signature_help(result: &serde_json::Value) {
    let active_signature = result["activeSignature"].as_u64().unwrap_or(0);
    let signatures = result["signatures"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for (index, signature) in signatures.iter().enumerate() {
        let mut label = signature["label"].as_str().unwrap_or("?").to_string();
        let active_parameter = signature["activeParameter"]
            .as_u64()
            .or_else(|| result["activeParameter"].as_u64());
        let parameter = active_parameter
            .and_then(|active| signature["parameters"].get(active as usize))
            .and_then(|parameter| parameter["label"].as_str());
        if let Some(parameter) = parameter
            && let Some(start) = label.find(parameter)
        {
            label.replace_range(start..start + parameter.len(), &format!("[{parameter}]"));
        }
        let marker = if index as u64 == active_signature {
            ">"
        } else {
            " "
        };
        println!("{marker} {}", terminal_text(&label));
    }
}

pub fn cmd_symbols(file: &str, json: bool) -> ExitCode {
    if json {
        return cmd_file_query("documentSymbols", file, json);
    }
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    match request_checked(
        &mut client,
        "documentSymbols",
        Some(serde_json::json!({ "uri": uri })),
    ) {
        Ok(result) => {
            let outline = outline_text(list_rows(&result));
            if outline.is_empty() {
                eprintln!("No symbols in {}", terminal_text(file));
            } else {
                print!("{outline}");
                print_page_footer(&result);
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

/// Document symbols as an indented outline, one symbol per line with its
/// 1-based line: `Method SetTier(var Cust: Record Customer)  :3`.
fn outline_text(symbols: &serde_json::Value) -> String {
    fn walk(symbols: &serde_json::Value, depth: usize, out: &mut String) {
        for symbol in symbols.as_array().into_iter().flatten() {
            let kind = text_field(symbol, "kind", "Symbol");
            let name = text_field(symbol, "name", "?");
            let detail = text_field(symbol, "detail", "");
            let line = symbol["range"]["start"]["line"]
                .as_u64()
                .map_or(0, |l| l + 1);
            let separator = if detail.starts_with('(') || detail.is_empty() {
                ""
            } else {
                " "
            };
            let _ = writeln!(
                out,
                "{:indent$}{kind} {name}{separator}{detail}  :{line}",
                "",
                indent = depth * 2
            );
            walk(&symbol["children"], depth + 1, out);
        }
    }
    let mut out = String::new();
    walk(symbols, 0, &mut out);
    out
}

pub fn cmd_folding(file: &str, json: bool) -> ExitCode {
    if json {
        return cmd_file_query("foldingRanges", file, json);
    }
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    match request_checked(
        &mut client,
        "foldingRanges",
        Some(serde_json::json!({ "uri": uri })),
    ) {
        Ok(result) => {
            let ranges = list_rows(&result)
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if ranges.is_empty() {
                eprintln!("No folding ranges in {}", terminal_text(file));
            } else {
                // 1-based, as the command's input and every other text output.
                for range in ranges {
                    let start = range["startLine"].as_u64().map_or(0, |line| line + 1);
                    let end = range["endLine"].as_u64().map_or(0, |line| line + 1);
                    let kind = text_field(range, "kind", "region");
                    println!("{start}-{end}  {kind}");
                }
                print_page_footer(&result);
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

pub fn cmd_tokens(file: &str, json: bool) -> ExitCode {
    cmd_file_query("semanticTokens", file, json)
}

fn cmd_file_query(method: &str, file: &str, json: bool) -> ExitCode {
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    let params = serde_json::json!({ "uri": uri });
    match request_checked(&mut client, method, Some(params)) {
        Ok(result) => {
            if json || !result.is_null() {
                print_json(&result);
            } else {
                eprintln!("No results for {}", terminal_text(file));
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

pub fn cmd_rename(
    file: &str,
    line: u32,
    col: u32,
    new_name: &str,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let mut client = match connect_local(None) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    let uri = match file_to_uri(file) {
        Ok(uri) => uri,
        Err(error) => return report_error(&error, json),
    };
    let params = serde_json::json!({
        "uri": uri,
        "line": line.saturating_sub(1),
        "character": col.saturating_sub(1),
        "newName": new_name,
    });
    match request_checked(&mut client, "rename", Some(params)) {
        Ok(result) => {
            let exit_code = rename_exit_code(&result);
            if exit_code == ExitCode::FAILURE {
                if json {
                    print_json(&result);
                } else {
                    eprintln!(
                        "Cannot rename symbol at {}:{line}:{col}",
                        terminal_text(file)
                    );
                }
                return exit_code;
            }
            if json {
                let (value, code) = rename_outcome(&result, json, dry_run, |changes| {
                    apply_rename(changes, &result["sourceDigests"])
                });
                if code == ExitCode::SUCCESS {
                    print_json(&value);
                }
                return code;
            }
            if let Some(changes) = result.get("changes").and_then(|v| v.as_object()) {
                let mut total_edits = 0;
                for edits in changes.values() {
                    if let Some(arr) = edits.as_array() {
                        total_edits += arr.len();
                    }
                }
                if dry_run {
                    for (uri, edits) in changes {
                        if let Some(arr) = edits.as_array() {
                            println!("{}: {} edit(s)", terminal_text(uri), arr.len());
                        }
                    }
                    eprintln!("\n{total_edits} total edits (dry run, not applied)");
                } else {
                    let files_changed: usize = match apply_rename(changes, &result["sourceDigests"])
                    {
                        Ok(files_changed) => files_changed,
                        Err(e) => {
                            eprintln!("Error applying edits: {}", terminal_text(&e));
                            return ExitCode::FAILURE;
                        }
                    };
                    eprintln!("{total_edits} edit(s) applied across {files_changed} file(s)");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => report_error(&e, json),
    }
}

fn rename_exit_code(result: &serde_json::Value) -> ExitCode {
    if result.is_null() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The value `rename --json` prints, and its exit code.
///
/// Without `dry_run` the edits are written first, as the human output does.
/// A write error goes through `report_error`, which prints the error object
/// itself. The value returned with that failure is `Null`, so the caller
/// prints nothing when the code is a failure.
fn rename_outcome(
    result: &serde_json::Value,
    json: bool,
    dry_run: bool,
    apply: impl FnOnce(&serde_json::Map<String, serde_json::Value>) -> Result<usize, String>,
) -> (serde_json::Value, ExitCode) {
    let empty = serde_json::Map::new();
    let changes = result
        .get("changes")
        .and_then(|v| v.as_object())
        .unwrap_or(&empty);
    let files_changed = if dry_run {
        None
    } else {
        match apply(changes) {
            Ok(files_changed) => Some(files_changed),
            Err(e) => return (serde_json::Value::Null, report_error(&e, json)),
        }
    };
    let mut value = result.clone();
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "applied".to_owned(),
            serde_json::Value::Bool(files_changed.is_some()),
        );
        if let Some(count) = files_changed {
            object.insert("filesChanged".to_owned(), serde_json::json!(count));
        }
    }
    (value, ExitCode::SUCCESS)
}

#[cfg(test)]
mod exit_status_tests {
    use super::*;

    #[test]
    fn lint_counts_findings_in_single_and_all_responses() {
        assert_eq!(
            lint_diagnostic_count(&serde_json::json!([{}, {}]), false).unwrap(),
            2
        );
        assert_eq!(
            lint_diagnostic_count(
                &serde_json::json!([
                    {"file": "a.al", "diagnostics": [{}]},
                    {"file": "b.al", "diagnostics": [{}, {}]}
                ]),
                true
            )
            .unwrap(),
            3
        );
        assert!(lint_diagnostic_count(&serde_json::json!({}), false).is_err());
    }

    #[test]
    fn unresolved_rename_is_a_failure_in_every_output_mode() {
        assert_eq!(
            rename_exit_code(&serde_json::Value::Null),
            ExitCode::FAILURE
        );
        assert_eq!(
            rename_exit_code(&serde_json::json!({"changes": {}})),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn json_rename_applies_the_edit_and_reports_the_files_changed() {
        let result = serde_json::json!({"changes": {"file:///a.al": [{}], "file:///b.al": [{}]}});
        let calls = std::cell::Cell::new(0);

        let (value, code) = rename_outcome(&result, true, false, |changes| {
            calls.set(calls.get() + 1);
            Ok(changes.len())
        });

        assert_eq!(calls.get(), 1);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(value["applied"], serde_json::json!(true));
        assert_eq!(value["filesChanged"], serde_json::json!(2));
    }

    #[test]
    fn json_rename_with_dry_run_writes_nothing() {
        let result = serde_json::json!({"changes": {"file:///a.al": [{}]}});

        let (value, code) = rename_outcome(&result, true, true, |_| {
            unreachable!("a dry run must not write")
        });

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(value["applied"], serde_json::json!(false));
        assert!(value.get("filesChanged").is_none());
    }

    #[test]
    fn json_rename_write_error_exits_1() {
        let result = serde_json::json!({"changes": {"file:///a.al": [{}]}});

        let (value, code) = rename_outcome(&result, true, false, |_| Err("disk full".to_owned()));

        assert_eq!(code, ExitCode::FAILURE);
        assert!(value.is_null());
    }
}

#[cfg(test)]
mod outline_tests {
    use super::outline_text;

    #[test]
    fn outline_indents_children_and_shows_one_based_lines() {
        let symbols = serde_json::json!([{
            "name": "Loyalty Mgt",
            "detail": "codeunit 50101",
            "kind": "Class",
            "range": { "start": { "line": 0, "character": 0 } },
            "children": [{
                "name": "SetTier",
                "detail": "(var Cust: Record Customer)",
                "kind": "Method",
                "range": { "start": { "line": 2, "character": 4 } }
            }]
        }]);
        assert_eq!(
            outline_text(&symbols),
            "Class Loyalty Mgt codeunit 50101  :1\n  Method SetTier(var Cust: Record Customer)  :3\n"
        );
    }
}

#[cfg(test)]
mod terminal_text_tests {
    use super::outline_text;

    #[test]
    fn the_symbols_outline_prints_a_crafted_object_name_escaped() {
        let symbols = serde_json::json!([{
            "name": "Bad\u{1b}[31m Name\u{1b}[0m",
            "detail": "codeunit 50170",
            "kind": "Class",
            "range": { "start": { "line": 0, "character": 0 } },
            "children": [{
                "name": "Sec7\u{1b}]0;pwned\u{7}",
                "detail": "(Tests: Text\u{1b}[2J)",
                "kind": "Method",
                "range": { "start": { "line": 2, "character": 4 } }
            }]
        }]);
        let text = outline_text(&symbols);
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert_eq!(
            text,
            "Class Bad\\u{1b}[31m Name\\u{1b}[0m codeunit 50170  :1\n  \
             Method Sec7\\u{1b}]0;pwned\\u{7}(Tests: Text\\u{1b}[2J)  :3\n"
        );
    }
}
