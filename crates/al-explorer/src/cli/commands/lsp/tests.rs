//! Test commands: discovery, coverage, single/affected/all runs, classification, and result history.

use std::fmt::Write as _;
use std::process::ExitCode;

use crate::cli::LiveArgs;
use crate::cli::commands::*;

fn test_client(live: &LiveArgs) -> Result<DaemonClient, String> {
    if live.live {
        connect(None)
    } else {
        connect_local(None)
    }
}

pub fn cmd_tests_discover(json: bool) -> ExitCode {
    run_command(
        "tests.discover",
        Some(serde_json::json!({})),
        json,
        None,
        |result| {
            let tests = list_rows(result).as_array().cloned().unwrap_or_default();
            if tests.is_empty() {
                eprintln!("No test codeunits found");
            } else {
                print!("{}", test_codeunits_text(&tests));
                eprintln!("\n{} test codeunit(s) found", tests.len());
            }
        },
    )
}

/// The lines `tests` prints, one per test codeunit.
fn test_codeunits_text(tests: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for t in tests {
        let name = text_field(t, "name", "?");
        let id = t.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let count = t
            .get("tests")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let _ = writeln!(out, "  Codeunit {id} \"{name}\" -- {count} test(s)");
    }
    out
}

pub fn cmd_tests_coverage(json: bool) -> ExitCode {
    run_command(
        "tests.coverage",
        Some(serde_json::json!({})),
        json,
        None,
        |result| {
            // The daemon returns `{ coverage: [{ testProcedure, covers: [...] }],
            // untested: [...] }`. The previous formatter read `coveredProcedures`/
            // `totalProcedures`, which the daemon never emits, so it always printed
            // "0/0 procedures (0%)". Derive real counts here.
            let coverage = result.get("coverage").and_then(|v| v.as_array());
            let untested = result.get("untested").and_then(|v| v.as_array());
            let test_count = coverage.map_or(0, Vec::len);
            let mut covered_set = std::collections::HashSet::new();
            if let Some(entries) = coverage {
                for entry in entries {
                    if let Some(covers) = entry.get("covers").and_then(|v| v.as_array()) {
                        for c in covers {
                            let object = c.get("object").and_then(|v| v.as_str()).unwrap_or("");
                            let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            covered_set.insert(format!("{object}::{name}"));
                        }
                    }
                }
            }
            let covered = covered_set.len();
            let untested_count = untested.map_or(0, Vec::len);
            let total = covered + untested_count;
            let pct = (covered * 100).checked_div(total).unwrap_or(0);
            println!(
                "Test coverage: {covered}/{total} procedures covered ({pct}%) \
                 across {test_count} test procedure(s)"
            );
            if let Some(entries) = untested {
                if !entries.is_empty() {
                    println!("\nUntested procedures ({untested_count}):");
                    for u in entries {
                        let object = text_field(u, "object", "?");
                        let name = text_field(u, "name", "?");
                        println!("  {object}::{name}");
                    }
                }
            }
        },
    )
}

/// `al test-run <codeunit> [--name <name>] [--method <method>] [--live ...]`
///
/// Sends a `tests.run` JSON-RPC request to the al-lsp daemon.
#[allow(clippy::too_many_arguments)]
pub fn cmd_test_run(
    codeunit: i64,
    name: Option<&str>,
    method: Option<&str>,
    config: Option<&str>,
    live: &LiveArgs,
    debug_context: Option<&str>,
    json: bool,
) -> ExitCode {
    let mut client = match test_client(live) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };

    let mut params = serde_json::json!({ "codeunit": codeunit });
    if let Some(n) = name {
        params["codeunitName"] = serde_json::Value::String(n.to_string());
    }
    if let Some(m) = method {
        params["method"] = serde_json::Value::String(method_argument(m));
    }
    if let Some(c) = config {
        params["config"] = serde_json::Value::String(c.to_string());
    }
    if let Some(id) = debug_context {
        params["debugContext"] = serde_json::Value::String(id.to_string());
    }
    if live.live {
        add_live_params(&mut params, live);
        set_command_timeout(&mut client, live_deadline(live));
    }

    match request_checked(&mut client, "tests.run", Some(params)) {
        Ok(mut result) => {
            let exit_code = match test_run_exit_code(&result) {
                Ok(code) => code,
                Err(error) => {
                    return report_error(&error, json);
                }
            };
            let no_test_ran = result.get("result").and_then(no_test_ran_reason);
            if let Some(reason) = &no_test_ran {
                eprintln!("{}", no_test_ran_line(reason));
            }
            if json {
                mark_no_test_ran(&mut result, no_test_ran.as_deref());
                print_json(&result);
            } else {
                if let Some(run) = result.get("result") {
                    print!("{}", test_run_text(run));
                } else {
                    println!("No test results returned");
                }
            }
            exit_code
        }
        Err(e) => report_error(&e, json),
    }
}

/// The `--method` value as test discovery names the method. The inline run
/// button passes the procedure name as the source spells it, so a quoted name
/// such as `"Posts Order"` arrives with its quotes.
fn method_argument(method: &str) -> String {
    use al_syntax::IdentifierText;
    method.unquote_identifier().into_owned()
}

/// The text `test-run` prints: the codeunit's counts and one line per
/// method.
fn test_run_text(run: &serde_json::Value) -> String {
    let mut out = String::new();
    let cu_name = text_field(run, "name", "?");
    let total = run.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let passed = run.get("passed").and_then(|v| v.as_u64()).unwrap_or(0);
    let failed = run.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
    let skipped = run.get("skipped").and_then(|v| v.as_u64()).unwrap_or(0);
    let _ = writeln!(
        out,
        "Codeunit \"{cu_name}\": {passed}/{total} passed, {failed} failed, {skipped} skipped"
    );
    if let Some(methods) = run.get("methods").and_then(|v| v.as_array()) {
        for m in methods {
            write_test_method(&mut out, m);
        }
    }
    out
}

/// Keep the failing method and its reason visible in the task terminal.
fn write_test_method(out: &mut String, method: &serde_json::Value) {
    let name = text_field(method, "name", "?");
    let icon = match method["status"].as_str() {
        Some("pass") => "✓",
        Some("fail") => "✗",
        _ => "~",
    };
    let _ = write!(out, "  {icon} {name}");
    if let Some(error) = method["error"].as_str() {
        let _ = write!(out, " -- {}", terminal_text(error));
    }
    let _ = writeln!(out);
}

/// The exit code of a `test-run` that selected tests and ran none of them,
/// because each was skipped or none was found.
pub(crate) const NO_TEST_RAN_EXIT: u8 = 4;

/// The exit codes of a live run without a failed assertion in which a test
/// timed out, lost its connection, or did not get a server at all.
pub(crate) const TIMED_OUT_EXIT: u8 = 5;
pub(crate) const DISCONNECTED_EXIT: u8 = 6;
pub(crate) const NO_TRANSPORT_EXIT: u8 = 7;

/// The exit code of a run with failed tests, from their `methods`: 1 when one
/// of them failed for a reason in the test itself, else the code of the most
/// basic fault, no server before a lost connection before a timeout.
fn failure_exit_code<'a>(methods: impl IntoIterator<Item = &'a serde_json::Value>) -> u8 {
    let code = methods
        .into_iter()
        .filter(|method| method["status"] == "fail")
        .map(|method| match method["failureKind"].as_str() {
            Some("infrastructure") => NO_TRANSPORT_EXIT,
            Some("disconnected") => DISCONNECTED_EXIT,
            Some("timeout") => TIMED_OUT_EXIT,
            _ => 1,
        })
        .max_by_key(|code| if *code == 1 { u8::MAX } else { *code });
    code.unwrap_or(1)
}

fn add_live_params(params: &mut serde_json::Value, live: &LiveArgs) {
    params["live"] = true.into();
    params["liveTimeoutMs"] = live.live_timeout_ms.into();
    if live.allow_production {
        params["allowProduction"] = true.into();
    }
    if let Some(company) = &live.company {
        params["company"] = company.as_str().into();
    }
}

/// How long the client waits for a live run: the limit of the run, and time to
/// load the project, sign in and report.
fn live_deadline(live: &LiveArgs) -> std::time::Duration {
    std::time::Duration::from_millis(live.live_timeout_ms) + std::time::Duration::from_secs(120)
}

/// The [`failure_exit_code`] of a run with failed tests,
/// [`NO_TEST_RAN_EXIT`] when no test ran, else 0.
fn test_run_exit_code(result: &serde_json::Value) -> Result<ExitCode, String> {
    let run = result.get("result");
    let failed = run
        .and_then(|run| run.get("failed"))
        .and_then(|value| value.as_u64())
        .ok_or_else(|| {
            "validated test-run response has no non-negative integer failed count".to_string()
        })?;
    if failed > 0 {
        let methods = run.and_then(|run| run["methods"].as_array());
        Ok(ExitCode::from(failure_exit_code(
            methods.into_iter().flatten(),
        )))
    } else if run.and_then(no_test_ran_reason).is_some() {
        Ok(ExitCode::from(NO_TEST_RAN_EXIT))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Why no test ran, when the codeunit result `run` has no passed and no
/// failed test: the error text of the first skipped method, or that the
/// codeunit has none. A method the codeunit does not declare is a failed test
/// and does not get here. `None` when a test ran.
fn no_test_ran_reason(run: &serde_json::Value) -> Option<String> {
    let count = |key: &str| run.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    if count("passed") + count("failed") > 0 {
        return None;
    }
    let methods = run["methods"].as_array().into_iter().flatten();
    Some(
        first_skip(methods)
            .unwrap_or("the codeunit declares no [Test] procedure")
            .to_owned(),
    )
}

fn first_skip<'a>(mut methods: impl Iterator<Item = &'a serde_json::Value>) -> Option<&'a str> {
    methods
        .find(|method| method["status"] == "skip")
        .map(|method| method["error"].as_str().unwrap_or("the test was skipped"))
}

/// The stderr line of a run where no test ran.
fn no_test_ran_line(reason: &str) -> String {
    format!("No test ran: {}", terminal_text(reason))
}

/// Add `noTestRan`, and `noTestRanReason` when no test ran, to the JSON
/// answer of `test-run` or `test-run-all`.
fn mark_no_test_ran(result: &mut serde_json::Value, reason: Option<&str>) {
    if let Some(map) = result.as_object_mut() {
        map.insert(
            "noTestRan".to_string(),
            serde_json::Value::Bool(reason.is_some()),
        );
        if let Some(reason) = reason {
            map.insert(
                "noTestRanReason".to_string(),
                serde_json::Value::String(reason.to_string()),
            );
        }
    }
}

/// `al-explorer test-affected <files...>` — show which tests touch any of the given files.
pub fn cmd_test_affected(files: &[String], json: bool) -> ExitCode {
    // Canonicalize client-side against the CLI's working directory. The daemon
    // canonicalizes from its own CWD, so a relative path supplied here would not
    // match the absolute paths in the daemon's file index. Resolve each path now
    // and error if any cannot be found, matching the test-snapshot diff pattern.
    let mut abs_files = Vec::with_capacity(files.len());
    for f in files {
        match std::path::Path::new(f).canonicalize() {
            Ok(p) => abs_files.push(p.display().to_string()),
            Err(e) => return report_error(&format!("Cannot resolve path '{f}': {e}"), json),
        }
    }
    let params = serde_json::json!({ "changedFiles": abs_files });
    run_command("tests.affected", Some(params), json, None, |result| {
        let affected = result
            .get("affected")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if affected.is_empty() {
            eprintln!("No tests touch the given files");
            return;
        }
        for t in &affected {
            let cu_name = text_field(t, "codeunitName", "?");
            let cu_id = t.get("codeunitId").and_then(|v| v.as_i64()).unwrap_or(0);
            let method = text_field(t, "methodName", "?");
            let line = t.get("line").and_then(|v| v.as_i64()).unwrap_or(0);
            println!("  Codeunit {cu_id} \"{cu_name}\" :: {method} (line {line})");
        }
        eprintln!("\n{} affected test(s)", affected.len());
    })
}

/// `al-explorer test-results [--codeunit ID] [--method NAME]` — show persisted test history.
pub fn cmd_test_results(codeunit: Option<i64>, method: Option<&str>, json: bool) -> ExitCode {
    let mut params = serde_json::json!({});
    if let Some(id) = codeunit {
        params["codeunitId"] = serde_json::Value::from(id);
    }
    if let Some(m) = method {
        params["methodName"] = method_argument(m).into();
    }
    run_command("tests.last_results", Some(params), json, None, |result| {
        if let Some(last) = result.get("lastResult") {
            if last.is_null() {
                eprintln!("No prior runs recorded for that (codeunit, method) pair.");
                return;
            }
            print!("{}", history_row_text(last));
            return;
        }
        let results = result
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if results.is_empty() {
            eprintln!("No test history recorded yet — run tests first.");
            return;
        }
        for r in &results {
            print!("{}", history_row_text(r));
        }
        eprintln!("\n{} record(s)", results.len());
    })
}

/// The lines `test-results` prints for one recorded run.
fn history_row_text(r: &serde_json::Value) -> String {
    let mut out = String::new();
    let cu = text_field(r, "codeunitName", "?");
    let cu_id = r.get("codeunitId").and_then(|v| v.as_i64()).unwrap_or(0);
    let method = text_field(r, "methodName", "?");
    let status = text_field(r, "status", "?");
    let icon = match status.as_str() {
        "pass" => "✓",
        "fail" => "✗",
        "skip" => "⊘",
        _ => "?",
    };
    let dur = r
        .get("durationMs")
        .and_then(|v| v.as_u64())
        .map(|n: u64| format!("{n}ms"))
        .unwrap_or_else(|| "—".to_string());
    let ts = r.get("timestamp").and_then(|v| v.as_u64()).unwrap_or(0);
    let _ = writeln!(
        out,
        "  {icon} [{cu_id} {cu}::{method}] {status} {dur}  (ts={ts})"
    );
    let err = text_field(r, "error", "");
    if !err.is_empty() {
        let _ = writeln!(out, "      {err}");
    }
    out
}

/// Human-readable note clarifying where a test with the given routing decision
/// **actually executes today** — not where the class name implies.
///
/// Keep this wording in lockstep with
/// `al_test::router::RoutingDecision::execution_note` (al-explorer talks to the
/// daemon over JSON-RPC and only sees the decision string, so it cannot call
/// that method directly).
fn classify_execution_note(decision: &str) -> &'static str {
    match decision {
        "interp" => "runs locally on the Rust interpreter",
        "interpRecord" => "runs locally with the in-memory record runtime",
        "snapshot" => "replays a captured snapshot, else routes to live BC",
        "liveBc" => "routes to live BC",
        _ => "",
    }
}

/// `al-explorer test-classify` — show the routing decision for every test.
pub fn cmd_test_classify(json: bool) -> ExitCode {
    run_command(
        "tests.classify",
        Some(serde_json::json!({})),
        json,
        None,
        |result| {
            let classifications = result
                .get("classifications")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if classifications.is_empty() {
                eprintln!("No test codeunits discovered");
                return;
            }
            eprintln!(
                "Routing class -> where the test actually runs today \
                 (`interp` and supported `interpRecord` tests execute locally):\n"
            );
            print!("{}", classifications_text(&classifications));
            eprintln!("\n{} test(s) classified", classifications.len());
        },
    )
}

/// The lines `test-classify` prints: each test, its routing class and where
/// it runs.
fn classifications_text(classifications: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for c in classifications {
        let cu = text_field(c, "codeunitName", "?");
        let method = text_field(c, "methodName", "?");
        let decision = text_field(c, "decision", "?");
        let reasons = c
            .get("reasons")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.get("message").and_then(|m| m.as_str()))
                    .map(terminal_text)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let note = classify_execution_note(&decision);
        let suffix = if reasons.is_empty() {
            String::new()
        } else {
            format!(" -- {reasons}")
        };
        if note.is_empty() {
            let _ = writeln!(out, "  [{decision:>12}] {cu} :: {method}{suffix}");
        } else {
            let _ = writeln!(out, "  [{decision:>12}] {cu} :: {method}  ({note}){suffix}");
        }
    }
    out
}

/// `al test-run-all [--parallel] [--junit-out X] [--cobertura-out Y] [--filter PATTERN] [--timeout-ms N] [--coverage]`
///
/// Runs every discovered test codeunit through the daemon's `tests.run_auto`
/// endpoint. One blocking request runs the whole suite, then a per-codeunit
/// summary and a final totals line are printed. Exits non-zero if any test
/// failed or none ran.
///
/// `--coverage` collects *dynamic* executed-line coverage on
/// interpreter-routed tests: the daemon returns a `coverage` object and, when
/// `--cobertura-out` is also given, writes a dynamic-mode Cobertura document.
#[allow(clippy::too_many_arguments)]
pub fn cmd_test_run_all(
    parallel: bool,
    timeout_ms: Option<u64>,
    junit_out: Option<&str>,
    cobertura_out: Option<&str>,
    filter: Option<&str>,
    coverage: bool,
    config: Option<&str>,
    live: &LiveArgs,
    json: bool,
) -> ExitCode {
    let mut params = serde_json::json!({ "parallel": parallel });
    if let Some(ms) = timeout_ms {
        params["timeoutMs"] = serde_json::Value::from(ms);
    }
    // The daemon resolves relative paths from its project root. The CLI
    // caller may be running inside a source folder of that project.
    for (key, path) in [("junitOut", junit_out), ("coberturaOut", cobertura_out)] {
        if let Some(path) = path {
            params[key] = match absolutize_path(path) {
                Ok(path) => path.into(),
                Err(error) => return report_error(&error, json),
            };
        }
    }
    if let Some(p) = filter {
        params["filter"] = serde_json::Value::String(p.to_string());
    }
    if coverage {
        params["coverage"] = serde_json::Value::Bool(true);
    }
    if let Some(name) = config {
        params["config"] = serde_json::Value::String(name.to_string());
    }

    let mut client = match test_client(live) {
        Ok(c) => c,
        Err(e) => return report_error(&e, json),
    };
    // A full run on the interpreter can take many minutes. The live tests of
    // the same run have their own limit.
    let mut deadline = std::time::Duration::from_secs(1800);
    if live.live {
        add_live_params(&mut params, live);
        deadline += live_deadline(live);
    }
    set_command_timeout(&mut client, deadline);

    match request_checked(&mut client, "tests.run_auto", Some(params)) {
        Ok(mut result) => {
            let summaries = result["summaries"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let methods = summaries
                .iter()
                .filter_map(|cu| cu["methods"].as_array())
                .flatten();
            let totals = &result["totals"];
            let passed = totals["passed"].as_u64().unwrap_or(0);
            let failed = totals["failed"].as_u64().unwrap_or(0);
            let mut no_test_ran = None;
            let exit_code = if failed > 0 {
                ExitCode::from(failure_exit_code(methods))
            } else if passed == 0 {
                let reason = match (first_skip(methods), filter) {
                    (Some(skip), _) => skip.to_owned(),
                    (None, Some(filter)) => {
                        format!("no [Test] procedure matched --filter '{filter}'")
                    }
                    (None, None) => "no [Test] procedures were discovered".to_owned(),
                };
                eprintln!("{}", no_test_ran_line(&reason));
                no_test_ran = Some(reason);
                ExitCode::from(NO_TEST_RAN_EXIT)
            } else {
                ExitCode::SUCCESS
            };
            if json {
                mark_no_test_ran(&mut result, no_test_ran.as_deref());
                print_json(&result);
                return exit_code;
            }

            for cu in summaries {
                let cu_name = text_field(cu, "name", "?");
                let total = cu["total"].as_u64().unwrap_or(0);
                let passed = cu["passed"].as_u64().unwrap_or(0);
                let failed = cu["failed"].as_u64().unwrap_or(0);
                let skipped = cu["skipped"].as_u64().unwrap_or(0);
                let icon = if failed > 0 {
                    "✗"
                } else if passed > 0 {
                    "✓"
                } else {
                    "~"
                };
                println!(
                    "{icon} {cu_name}: {passed}/{total} passed, {failed} failed, {skipped} skipped"
                );
                let mut details = String::new();
                for method in cu["methods"].as_array().into_iter().flatten() {
                    if method["status"] != "pass" {
                        write_test_method(&mut details, method);
                    }
                }
                print!("{details}");
            }

            let total = totals["total"].as_u64().unwrap_or(0);
            let skipped = totals["skipped"].as_u64().unwrap_or(0);
            eprintln!("\nTotal: {passed}/{total} passed, {failed} failed, {skipped} skipped");
            if let Some(kinds) = failure_kinds_text(&result) {
                eprintln!("{kinds}");
            }
            exit_code
        }
        Err(e) => report_error(&e, json),
    }
}

/// The failed tests that have no verdict from an assertion, by reason. `None`
/// when there are none.
fn failure_kinds_text(result: &serde_json::Value) -> Option<String> {
    let kinds = result["totals"]["failureKinds"].as_object()?;
    let parts: Vec<_> = kinds
        .iter()
        .map(|(kind, count)| {
            let reason = match kind.as_str() {
                "timeout" => "timed out",
                "disconnected" => "lost the connection",
                "infrastructure" => "could not run",
                "notReported" => "not reported by the server",
                other => other,
            };
            [&count.to_string(), reason].join(" ")
        })
        .collect();
    Some(format!(
        "Of the failed tests: {}",
        terminal_text(&parts.join(", "))
    ))
}

#[cfg(test)]
mod classify_note_tests {
    use super::classify_execution_note;

    #[test]
    fn interp_record_note_says_local_record_runtime() {
        let note = classify_execution_note("interpRecord");
        assert!(note.contains("locally"), "got: {note:?}");
        assert!(note.contains("record"), "got: {note:?}");
    }

    #[test]
    fn both_interpreter_tiers_are_local() {
        assert!(classify_execution_note("interp").contains("locally"));
        assert!(classify_execution_note("interpRecord").contains("locally"));
        assert!(!classify_execution_note("liveBc").contains("locally"));
        assert!(!classify_execution_note("snapshot").contains("locally"));
    }

    #[test]
    fn unknown_decision_has_no_note() {
        assert_eq!(classify_execution_note("???"), "");
    }
}

#[cfg(test)]
mod method_argument_tests {
    use super::method_argument;

    #[test]
    fn a_quoted_method_name_loses_its_quotes() {
        assert_eq!(method_argument("\"Posts Order\""), "Posts Order");
        assert_eq!(
            method_argument("\"Cust \"\"Main\"\" Rec\""),
            "Cust \"Main\" Rec"
        );
    }

    #[test]
    fn a_plain_method_name_is_unchanged() {
        assert_eq!(method_argument("PostsOrder"), "PostsOrder");
    }
}

#[cfg(test)]
mod exit_status_tests {
    use super::*;

    #[test]
    fn single_test_run_fails_when_any_method_failed() {
        assert_eq!(
            test_run_exit_code(&serde_json::json!({"result": {"passed": 1, "failed": 0}})).unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(
            test_run_exit_code(&serde_json::json!({"result": {"failed": 1}})).unwrap(),
            ExitCode::FAILURE
        );
        assert!(test_run_exit_code(&serde_json::json!({"result": {}})).is_err());
    }

    const SKIP: &str = "Skipped: runs on live BC, which needs the TestRunnerHub client";

    fn one_skipped() -> serde_json::Value {
        serde_json::json!({"result": {
            "name": "Live Tests", "total": 1, "passed": 0, "failed": 0, "skipped": 1,
            "methods": [{"name": "Quoted Name", "status": "skip", "error": SKIP}],
        }})
    }

    /// One selected test that is skipped: exit 4 and a stderr line with the
    /// skip reason.
    #[test]
    fn a_run_where_the_one_test_is_skipped_exits_4() {
        let result = one_skipped();
        assert_eq!(
            test_run_exit_code(&result).unwrap(),
            ExitCode::from(NO_TEST_RAN_EXIT)
        );
        let reason = no_test_ran_reason(&result["result"]).expect("no test ran");
        assert_eq!(no_test_ran_line(&reason), format!("No test ran: {SKIP}"));
    }

    #[test]
    fn each_fault_of_a_live_run_has_its_exit_code() {
        let run = |kinds: &[Option<&str>]| {
            let methods: Vec<_> = kinds
                .iter()
                .map(|kind| serde_json::json!({"status": "fail", "failureKind": kind}))
                .chain([serde_json::json!({"status": "pass"})])
                .collect();
            failure_exit_code(&methods)
        };
        assert_eq!(run(&[None]), 1);
        assert_eq!(run(&[Some("notReported")]), 1);
        assert_eq!(run(&[Some("timeout")]), TIMED_OUT_EXIT);
        assert_eq!(run(&[Some("disconnected")]), DISCONNECTED_EXIT);
        assert_eq!(run(&[Some("infrastructure")]), NO_TRANSPORT_EXIT);
        assert_eq!(
            run(&[
                Some("timeout"),
                Some("infrastructure"),
                Some("disconnected")
            ]),
            NO_TRANSPORT_EXIT
        );
        assert_eq!(run(&[Some("infrastructure"), None]), 1);
        assert_eq!(
            test_run_exit_code(&serde_json::json!({"result": {
                "passed": 0, "failed": 1,
                "methods": [{"status": "fail", "failureKind": "timeout"}],
            }}))
            .unwrap(),
            ExitCode::from(TIMED_OUT_EXIT)
        );
        assert_eq!(
            failure_kinds_text(&serde_json::json!({
                "totals": {"failureKinds": {"disconnected": 1, "timeout": 2}},
            }))
            .as_deref(),
            Some("Of the failed tests: 1 lost the connection, 2 timed out")
        );
    }

    /// A codeunit with no method that matched also ran nothing.
    #[test]
    fn a_run_with_no_matching_test_exits_4() {
        let result = serde_json::json!({"result": {
            "name": "Tests", "total": 0, "passed": 0, "failed": 0, "skipped": 0, "methods": [],
        }});
        assert_eq!(
            test_run_exit_code(&result).unwrap(),
            ExitCode::from(NO_TEST_RAN_EXIT)
        );
        assert_eq!(
            no_test_ran_reason(&result["result"]).as_deref(),
            Some("the codeunit declares no [Test] procedure")
        );
    }

    /// One test passed and one was skipped: exit 0, and the text shows the
    /// skipped count.
    #[test]
    fn a_mixed_run_keeps_exit_0() {
        let result = serde_json::json!({"result": {
            "name": "Tests", "total": 2, "passed": 1, "failed": 0, "skipped": 1,
            "methods": [
                {"name": "Local", "status": "pass"},
                {"name": "Live", "status": "skip", "error": SKIP},
            ],
        }});
        assert_eq!(test_run_exit_code(&result).unwrap(), ExitCode::SUCCESS);
        assert!(no_test_ran_reason(&result["result"]).is_none());
        assert!(test_run_text(&result["result"]).contains("1/2 passed, 0 failed, 1 skipped"));
    }

    /// The JSON answer carries the fact in `noTestRan` and the reason.
    #[test]
    fn the_json_answer_says_no_test_ran() {
        let mut result = one_skipped();
        let reason = no_test_ran_reason(&result["result"]);
        mark_no_test_ran(&mut result, reason.as_deref());
        assert_eq!(result["noTestRan"], serde_json::Value::Bool(true));
        assert_eq!(result["noTestRanReason"], SKIP);
        assert_eq!(result["result"]["skipped"], 1, "the run stays as it was");

        let mut mixed = serde_json::json!({"result": {"passed": 1, "failed": 0}});
        mark_no_test_ran(&mut mixed, None);
        assert_eq!(mixed["noTestRan"], serde_json::Value::Bool(false));
        assert!(mixed.get("noTestRanReason").is_none());
    }
}

#[cfg(test)]
mod terminal_text_tests {
    use super::{classifications_text, history_row_text, test_codeunits_text, test_run_text};

    const COLOURED: &str = "Bad\u{1b}[31m Name\u{1b}[0m";
    const TITLE: &str = "Sec7 Caller\u{1b}]0;pwned\u{7}";
    const CLEAR: &str = "Sec7 Tests\u{1b}[2J";

    fn assert_escaped(text: &str) {
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert!(text.contains(r"Sec7 Tests\u{1b}[2J"), "got: {text}");
    }

    #[test]
    fn test_codeunit_and_method_names_print_escaped() {
        let codeunits = [serde_json::json!({"name": CLEAR, "id": 50172, "tests": [{}, {}]})];
        let text = test_codeunits_text(&codeunits);
        assert_escaped(&text);
        assert_eq!(
            text,
            "  Codeunit 50172 \"Sec7 Tests\\u{1b}[2J\" -- 2 test(s)\n"
        );

        let run = serde_json::json!({
            "name": CLEAR, "total": 1, "passed": 0, "failed": 1, "skipped": 0,
            "methods": [{"name": COLOURED, "status": "fail", "error": TITLE}]
        });
        let text = test_run_text(&run);
        assert_escaped(&text);
        assert!(
            text.contains(r"  ✗ Bad\u{1b}[31m Name\u{1b}[0m -- Sec7 Caller\u{1b}]0;pwned\u{7}"),
            "got: {text}"
        );

        let row = serde_json::json!({
            "codeunitName": CLEAR, "codeunitId": 50172, "methodName": COLOURED,
            "status": "fail", "durationMs": 4, "timestamp": 1, "error": TITLE
        });
        assert_escaped(&history_row_text(&row));

        let classified = [serde_json::json!({
            "codeunitName": CLEAR, "methodName": COLOURED, "decision": "interp",
            "reasons": [{"message": TITLE}]
        })];
        let text = classifications_text(&classified);
        assert_escaped(&text);
        assert!(
            text.contains("(runs locally on the Rust interpreter)"),
            "got: {text}"
        );
    }
}
