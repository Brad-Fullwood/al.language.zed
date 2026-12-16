//! What a daemon operation achieved, as one value for every `tools/call`.
//!
//! A daemon method answers with a result when it ran to the end, also when
//! the build it ran found errors or a test failed. Each method says so in its
//! own fields. This module reads those fields, with the same rules as the
//! `al-explorer` exit codes.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Succeeded,
    Partial,
    Failed,
    Skipped,
    Empty,
}

impl Outcome {
    pub(super) const ALL: [Outcome; 5] = [
        Outcome::Succeeded,
        Outcome::Partial,
        Outcome::Failed,
        Outcome::Skipped,
        Outcome::Empty,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Outcome::Succeeded => "succeeded",
            Outcome::Partial => "partial",
            Outcome::Failed => "failed",
            Outcome::Skipped => "skipped",
            Outcome::Empty => "empty",
        }
    }

    /// Whether the call sets MCP's `isError`: some of the work failed.
    pub(super) fn is_error(self) -> bool {
        matches!(self, Outcome::Failed | Outcome::Partial)
    }
}

/// An outcome, with a sentence for every outcome other than `Succeeded`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Operation {
    pub(super) outcome: Outcome,
    pub(super) detail: Option<String>,
}

impl Operation {
    fn succeeded() -> Self {
        Self {
            outcome: Outcome::Succeeded,
            detail: None,
        }
    }

    pub(super) fn new(outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            outcome,
            detail: Some(detail.into()),
        }
    }
}

/// The outcome of `method` from the result it answered with. A query that
/// finds problems, or nothing, has succeeded: the findings are its answer.
pub(super) fn of_result(method: &str, result: &Value) -> Operation {
    match method {
        "tests.run" => test_run(&result["result"], rows(&result["result"], "methods")),
        "tests.run_batch" | "tests.run_auto" => test_run(
            &result["totals"],
            rows(result, "summaries")
                .iter()
                .filter_map(|summary| summary["methods"].as_array())
                .flatten(),
        ),
        "tests.mutate" => mutation(result),
        "tests.snapshot_capture" if count(&result["testResult"], "failed") > 0 => Operation::new(
            Outcome::Failed,
            format!(
                "The snapshot was captured from a test run with {} failed method(s)",
                count(&result["testResult"], "failed")
            ),
        ),
        "tests.snapshot_replay" if result["matched"] == false => Operation::new(
            Outcome::Failed,
            format!(
                "The replay differs from the snapshot in {} place(s)",
                rows(result, "divergences").len()
            ),
        ),
        "downloadSymbols" => download(result),
        "sortMembers" => sort(result),
        "clearCache"
            if text(result, "error").is_some()
                || (result["existed"] == true && result["deleted"] == false) =>
        {
            Operation::new(
                Outcome::Failed,
                text(result, "error").unwrap_or("The cache was not deleted"),
            )
        }
        "debug" if text(result, "status") == Some("no active debug session") => {
            Operation::new(Outcome::Empty, "There is no active debug session")
        }
        "snapshot" | "profiling" if text(result, "status") == Some("Failed") => Operation::new(
            Outcome::Failed,
            "The server reports that the capture failed",
        ),
        "profiling" if text(result, "state") == Some("invalid") => Operation::new(
            Outcome::Failed,
            text(result, "message").unwrap_or("The profile cannot be read"),
        ),
        "snapshot" | "profiling" if result["empty"] == true => Operation::new(
            Outcome::Empty,
            text(result, "message").unwrap_or("The server returned nothing"),
        ),
        "xlf.generate" if result["path"].is_null() => Operation::new(
            Outcome::Empty,
            text(result, "message").unwrap_or("There is no translatable text"),
        ),
        "rename" if result.is_null() => Operation::new(
            Outcome::Empty,
            "There is nothing to rename at this position",
        ),
        _ if result["success"] == false => Operation::new(Outcome::Failed, build_failure(result)),
        _ => Operation::succeeded(),
    }
}

fn count(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.trim().is_empty())
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// A test run with a failed test has failed. One where no test passed or
/// failed has the first skipped method's reason, or found no test.
fn test_run<'a>(totals: &Value, methods: impl IntoIterator<Item = &'a Value>) -> Operation {
    let (passed, failed) = (count(totals, "passed"), count(totals, "failed"));
    if passed > 0 && failed == 0 {
        return Operation::succeeded();
    }
    let status = if failed > 0 { "fail" } else { "skip" };
    let first = methods
        .into_iter()
        .find(|method| text(method, "status") == Some(status));
    if failed > 0 {
        let first = first
            .map(|method| {
                format!(
                    ". First: {}: {}",
                    text(method, "name").unwrap_or("?"),
                    text(method, "error").unwrap_or("no error text")
                )
            })
            .unwrap_or_default();
        let kinds: Vec<_> = totals["failureKinds"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect();
        let kinds = if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({})", kinds.join(", "))
        };
        return Operation::new(
            Outcome::Failed,
            format!("{failed} of {} tests failed{kinds}{first}", passed + failed),
        );
    }
    match first {
        Some(method) => Operation::new(
            Outcome::Skipped,
            text(method, "error").unwrap_or("the test was skipped"),
        ),
        None => Operation::new(Outcome::Empty, "no test was found"),
    }
}

fn mutation(result: &Value) -> Operation {
    let baseline = rows(result, "baselineFailed").len();
    if baseline > 0 {
        return Operation::new(
            Outcome::Failed,
            format!("{baseline} test(s) fail without a mutation, so no mutant ran"),
        );
    }
    let not_run = count(result, "errored") + count(result, "unscored");
    // `survived` counts the unscored mutants too.
    let all = count(result, "killed") + count(result, "survived") + count(result, "errored");
    if all == 0 {
        Operation::new(Outcome::Empty, "There is no mutant to run")
    } else if not_run == 0 {
        Operation::succeeded()
    } else {
        Operation::new(
            part_or_all(not_run, all),
            format!("{not_run} of {all} mutants have no score"),
        )
    }
}

fn part_or_all(failed: u64, all: u64) -> Outcome {
    if failed < all {
        Outcome::Partial
    } else {
        Outcome::Failed
    }
}

fn download(result: &Value) -> Operation {
    let (downloaded, failed) = (count(result, "downloaded"), count(result, "failed"));
    if failed > 0 {
        let first = rows(result, "results")
            .iter()
            .find(|row| text(row, "status") == Some("error"))
            .map(|row| {
                format!(
                    ". First: {}: {}",
                    text(row, "name").unwrap_or("?"),
                    text(row, "error").unwrap_or("no error text")
                )
            })
            .unwrap_or_default();
        return Operation::new(
            part_or_all(failed, downloaded + failed),
            format!(
                "{failed} of {} downloads failed{first}",
                downloaded + failed
            ),
        );
    }
    if downloaded == 0 && count(result, "skipped") == 0 {
        return Operation::new(Outcome::Empty, "The project has no dependency to download");
    }
    Operation::succeeded()
}

fn sort(result: &Value) -> Operation {
    let files = rows(result, "files");
    let mut refused = files.iter().filter(|file| text(file, "reason").is_some());
    let Some(first) = refused.next() else {
        return Operation::succeeded();
    };
    let refused = 1 + refused.count();
    Operation::new(
        part_or_all(refused as u64, files.len() as u64),
        format!(
            "{refused} of {} files were not sorted. First: {}: {}",
            files.len(),
            text(first, "file").unwrap_or("?"),
            text(first, "reason").unwrap_or_default()
        ),
    )
}

/// Why a build or a publish failed: its first error, or the step that failed.
fn build_failure(result: &Value) -> String {
    let mut errors = rows(result, "diagnostics").iter().filter(|diagnostic| {
        text(diagnostic, "severity").is_some_and(|severity| severity.eq_ignore_ascii_case("error"))
    });
    if let Some(first) = errors.next() {
        return format!(
            "{} error(s). First: {}: {}",
            1 + errors.count(),
            text(first, "code").unwrap_or("?"),
            text(first, "message").unwrap_or("no error text")
        );
    }
    if let Some(step) = rows(result, "steps")
        .iter()
        .find(|step| step["success"] == false)
    {
        return format!(
            "{}: {}",
            text(step, "phase").unwrap_or("?"),
            text(step, "message").unwrap_or("no error text")
        );
    }
    text(result, "error")
        .or_else(|| text(result, "output"))
        .unwrap_or("The operation reports that it failed")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn outcome(method: &str, result: Value) -> (&'static str, String) {
        let operation = of_result(method, &result);
        (
            operation.outcome.as_str(),
            operation.detail.unwrap_or_default(),
        )
    }

    #[test]
    fn a_build_that_failed_names_its_first_error() {
        let error =
            json!({"severity": "error", "code": "AL1022", "message": "A package is missing"});
        let warning = json!({"severity": "warning", "code": "AA0001", "message": "x"});
        for method in ["compile", "package", "publish"] {
            assert_eq!(
                outcome(
                    method,
                    json!({"success": false, "diagnostics": [warning, error]})
                ),
                (
                    "failed",
                    "1 error(s). First: AL1022: A package is missing".to_string()
                )
            );
            assert_eq!(
                outcome(method, json!({"success": true, "diagnostics": [warning]})),
                ("succeeded", String::new())
            );
        }
        assert_eq!(
            outcome(
                "publish",
                json!({"success": false, "diagnostics": [], "steps": [
                    {"phase": "compile", "success": true, "message": "ok"},
                    {"phase": "upload", "success": false, "message": "HTTP 403"},
                ]})
            ),
            ("failed", "upload: HTTP 403".to_string())
        );
    }

    #[test]
    fn a_test_run_is_failed_skipped_or_empty() {
        let run = |passed: u64, failed: u64, methods: Value| {
            let summary = json!({
                "total": passed + failed, "passed": passed, "failed": failed, "skipped": 0,
                "methods": methods,
            });
            let one = outcome("tests.run", json!({"result": summary}));
            let many = json!({"summaries": [summary], "totals": summary});
            assert_eq!(outcome("tests.run_auto", many.clone()), one);
            assert_eq!(outcome("tests.run_batch", many), one);
            one
        };
        let skip = json!({"name": "C", "status": "skip", "error": "needs a server"});
        let fail = json!({"name": "B", "status": "fail", "error": "expected 1"});
        assert_eq!(
            run(1, 1, json!([{"name": "A", "status": "pass"}, skip, fail])),
            (
                "failed",
                "1 of 2 tests failed. First: B: expected 1".to_string()
            )
        );
        let lost = json!({
            "totals": {"passed": 0, "failed": 3, "failureKinds": {"disconnected": 2, "timeout": 1}},
            "summaries": [],
        });
        assert_eq!(
            outcome("tests.run_auto", lost).1,
            "3 of 3 tests failed (2 disconnected, 1 timeout)"
        );
        assert_eq!(run(1, 0, json!([skip])), ("succeeded", String::new()));
        assert_eq!(
            run(0, 0, json!([skip])),
            ("skipped", "needs a server".to_string())
        );
        assert_eq!(
            run(0, 0, json!([])),
            ("empty", "no test was found".to_string())
        );
    }

    #[test]
    fn a_download_is_partial_when_some_packages_arrived() {
        let download = |downloaded: u64, failed: u64, skipped: u64| {
            let failure = json!({"name": "Base", "status": "error", "error": "404"});
            outcome(
                "downloadSymbols",
                json!({
                    "downloaded": downloaded, "failed": failed, "skipped": skipped,
                    "results": [failure],
                }),
            )
        };
        assert_eq!(
            download(3, 1, 0),
            (
                "partial",
                "1 of 4 downloads failed. First: Base: 404".to_string()
            )
        );
        assert_eq!(download(0, 1, 2).0, "failed");
        assert_eq!(download(2, 0, 0).0, "succeeded");
        assert_eq!(download(0, 0, 2).0, "succeeded");
        assert_eq!(download(0, 0, 0).0, "empty");
    }

    #[test]
    fn the_other_operations_read_their_own_fields() {
        let cases = [
            (
                "tests.mutate",
                json!({"killed": 1, "survived": 1, "errored": 0, "unscored": 0}),
                "succeeded",
            ),
            (
                "tests.mutate",
                json!({"killed": 1, "survived": 1, "errored": 0, "unscored": 1}),
                "partial",
            ),
            (
                "tests.mutate",
                json!({"killed": 0, "survived": 0, "errored": 2, "unscored": 0}),
                "failed",
            ),
            (
                "tests.mutate",
                json!({"killed": 0, "survived": 0, "errored": 0, "unscored": 0}),
                "empty",
            ),
            (
                "tests.mutate",
                json!({"killed": 0, "survived": 0, "errored": 0, "unscored": 0, "baselineFailed": [{}]}),
                "failed",
            ),
            (
                "tests.snapshot_capture",
                json!({"captured": true, "testResult": {"failed": 1}}),
                "failed",
            ),
            (
                "tests.snapshot_capture",
                json!({"captured": true, "testResult": {"failed": 0}}),
                "succeeded",
            ),
            (
                "tests.snapshot_replay",
                json!({"matched": false, "divergences": [{}]}),
                "failed",
            ),
            (
                "tests.snapshot_replay",
                json!({"matched": true, "divergences": []}),
                "succeeded",
            ),
            (
                "sortMembers",
                json!({"files": [{"file": "a", "reason": "x"}, {"file": "b"}]}),
                "partial",
            ),
            (
                "sortMembers",
                json!({"files": [{"file": "a", "reason": "x"}]}),
                "failed",
            ),
            ("sortMembers", json!({"changed": false}), "succeeded"),
            (
                "clearCache",
                json!({"existed": true, "deleted": false, "error": "denied"}),
                "failed",
            ),
            (
                "clearCache",
                json!({"existed": false, "deleted": false}),
                "succeeded",
            ),
            (
                "debug",
                json!({"cmd": "stop", "status": "no active debug session"}),
                "empty",
            ),
            (
                "debug",
                json!({"cmd": "stop", "status": "stopped"}),
                "succeeded",
            ),
            (
                "snapshot",
                json!({"cmd": "status", "status": "Failed"}),
                "failed",
            ),
            ("snapshot", json!({"cmd": "finish", "empty": true}), "empty"),
            (
                "profiling",
                json!({"cmd": "stop", "empty": false}),
                "succeeded",
            ),
            (
                "profiling",
                json!({"cmd": "analyze", "state": "invalid", "empty": false}),
                "failed",
            ),
            (
                "profiling",
                json!({"cmd": "analyze", "state": "empty", "empty": true}),
                "empty",
            ),
            ("xlf.generate", json!({"path": null, "units": 0}), "empty"),
            ("rename", Value::Null, "empty"),
            ("search", json!([]), "succeeded"),
            ("lint", json!([{"severity": "error"}]), "succeeded"),
        ];
        for (method, result, expected) in cases {
            let operation = of_result(method, &result);
            assert_eq!(operation.outcome.as_str(), expected, "{method} {result}");
            assert_eq!(
                operation.detail.is_none(),
                operation.outcome == Outcome::Succeeded,
                "{method} {result}"
            );
        }
    }
}
