//! Runtime validation for daemon responses consumed by manual CLI commands.
//!
//! The daemon is a separate process and JSON-RPC is an untyped boundary. Human
//! formatters must not turn a missing field into `0`, `false`, `?`, or an empty
//! list and then exit successfully. These contracts validate every field that a
//! manual formatter relies on before any output or exit-code decision is made.

use serde_json::Value;

#[derive(Clone, Copy)]
enum Kind {
    String,
    Integer,
    Unsigned,
    Number,
    Boolean,
    Array,
    Object,
}

impl Kind {
    fn matches(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Integer => value.is_i64(),
            Self::Unsigned => value.is_u64(),
            Self::Number => value.is_number(),
            Self::Boolean => value.is_boolean(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Integer => "an integer",
            Self::Unsigned => "a non-negative integer",
            Self::Number => "a number",
            Self::Boolean => "a boolean",
            Self::Array => "an array",
            Self::Object => "an object",
        }
    }
}

pub(super) fn validate(method: &str, params: Option<&Value>, result: &Value) -> Result<(), String> {
    let validation = match method {
        "compile" | "package" => validate_build(result),
        "publish" => fields(
            result,
            "publish",
            &[
                ("success", Kind::Boolean),
                ("server", Kind::String),
                ("method", Kind::String),
                ("compiler", Kind::String),
                ("diagnostics", Kind::Array),
                ("steps", Kind::Array),
            ],
        ),
        "debug" => validate_debug(params, result),
        "snapshot" => validate_snapshot(params, result),
        "profiling" => validate_profiling(params, result),
        "trace" => array_objects(
            result,
            "trace",
            &[
                ("depth", Kind::Unsigned),
                ("edgeType", Kind::String),
                ("nodeType", Kind::String),
                ("name", Kind::String),
                ("object", Kind::String),
            ],
        ),
        "graphExport" => validate_graph_export(params, result),
        "deadCode" => array_objects(
            result,
            "deadCode",
            &[
                ("k", Kind::String),
                ("n", Kind::String),
                ("obj", Kind::String),
                ("f", Kind::String),
                ("l", Kind::Unsigned),
                ("confidence", Kind::String),
            ],
        ),
        "impact" => {
            fields(
                result,
                "impact",
                &[("symbol", Kind::String), ("impacted", Kind::Array)],
            )?;
            named_array_objects(
                result,
                "impacted",
                &[
                    ("k", Kind::String),
                    ("id", Kind::Integer),
                    ("n", Kind::String),
                    ("type", Kind::String),
                ],
            )?;
            for (index, entry) in result["impacted"]
                .as_array()
                .ok_or_else(|| "impact.impacted must be an array".to_string())?
                .iter()
                .enumerate()
            {
                optional_kind(entry, "field", Kind::String, false)?;
                optional_kind(entry, "proc", Kind::String, false)?;
                optional_kind(entry, "package", Kind::String, false)
                    .map_err(|reason| format!("impact.impacted[{index}]: {reason}"))?;
            }
            Ok(())
        }
        "tableImpact" => validate_table_impact(result),
        "traceChain" => validate_trace_chain(result),
        "eventMap" => validate_event_map(result),
        "suggestEvent" => validate_suggest_event(result),
        "clearCache" => {
            fields(
                result,
                "clearCache",
                &[
                    ("deleted", Kind::Boolean),
                    ("existed", Kind::Boolean),
                    ("path", Kind::String),
                ],
            )?;
            optional_kind(result, "error", Kind::String, true)
        }
        "shutdown" => fields(result, "shutdown", &[("shutdownRequested", Kind::Boolean)]),
        "setup" => validate_setup(result),
        "downloadSymbols" => validate_download_symbols(result),
        "environmentVersion" => {
            optional_kind(result, "version", Kind::String, true)?;
            optional_kind(result, "reason", Kind::String, false)
        }
        "lint" => validate_lint(params, result),
        "format" => validate_format(params, result),
        "hover" => {
            if result.is_null() {
                Ok(())
            } else {
                fields(result, "hover", &[("contents", Kind::String)])
            }
        }
        "definition" | "typeDefinition" | "declaration" | "implementation" => {
            validate_locations_or_null(result, method)
        }
        "references" => {
            if result.is_null() {
                Ok(())
            } else {
                validate_location_array(result, "references")
            }
        }
        "signatureHelp" => {
            if result.is_null() {
                Ok(())
            } else {
                fields(result, "signatureHelp", &[("signatures", Kind::Array)])
            }
        }
        "completions" => array_objects(result, "completions", &[("label", Kind::String)]),
        "documentSymbols" => {
            if result.is_null() {
                Ok(())
            } else {
                array_objects(
                    result,
                    "documentSymbols",
                    &[
                        ("name", Kind::String),
                        ("kind", Kind::String),
                        ("range", Kind::Object),
                    ],
                )
            }
        }
        "foldingRanges" => {
            if result.is_null() {
                Ok(())
            } else {
                array_objects(
                    result,
                    "foldingRanges",
                    &[("startLine", Kind::Unsigned), ("endLine", Kind::Unsigned)],
                )
            }
        }
        "semanticTokens" => {
            if result.is_null() {
                Ok(())
            } else {
                array_objects(
                    result,
                    "semanticTokens",
                    &[
                        ("deltaLine", Kind::Unsigned),
                        ("deltaStart", Kind::Unsigned),
                        ("length", Kind::Unsigned),
                        ("tokenType", Kind::Unsigned),
                        ("tokenModifiers", Kind::Unsigned),
                    ],
                )
            }
        }
        "rename" => validate_workspace_edit_or_null(result),
        "permissions" => {
            fields(
                result,
                "permissions",
                &[
                    ("format", Kind::String),
                    ("content", Kind::String),
                    ("objectCount", Kind::Unsigned),
                    // The files the collector could not read. A consumer that
                    // does not look at these reports a set as complete when it
                    // omits an object.
                    ("skipped", Kind::Array),
                ],
            )?;
            named_array_objects(
                result,
                "skipped",
                &[("path", Kind::String), ("reason", Kind::String)],
            )
        }
        "parse" => {
            fields(
                result,
                "parse",
                &[
                    ("errors", Kind::Unsigned),
                    ("nodeCount", Kind::Unsigned),
                    ("parseTimeMs", Kind::Number),
                    ("parseErrors", Kind::Array),
                ],
            )?;
            named_array_objects(
                result,
                "parseErrors",
                &[
                    ("line", Kind::Unsigned),
                    ("column", Kind::Unsigned),
                    ("message", Kind::String),
                ],
            )
        }
        "inlayHints" => array_objects(result, "inlayHints", &[("position", Kind::Object)]),
        "fix" => fields(
            result,
            "fix",
            &[
                ("diagnostics", Kind::Unsigned),
                ("fixes", Kind::Unsigned),
                ("dryRun", Kind::Boolean),
            ],
        ),
        "authenticate" => validate_authenticate(params, result),
        "newProject" => {
            fields(
                result,
                "newProject",
                &[("projectDir", Kind::String), ("filesCreated", Kind::Array)],
            )?;
            let files_created = result
                .get("filesCreated")
                .ok_or_else(|| "newProject is missing required field 'filesCreated'".to_string())?;
            string_array(files_created, "newProject.filesCreated")
        }
        "metrics" => validate_metrics(params, result),
        "profiler.hints" => array_objects(
            result,
            "profiler.hints",
            &[
                ("procedure", Kind::String),
                ("object", Kind::String),
                ("selfTimeMs", Kind::Number),
                ("hitCount", Kind::Unsigned),
            ],
        ),
        "sortMembers" => {
            fields(
                result,
                "sortMembers",
                &[("changed", Kind::Boolean), ("dryRun", Kind::Boolean)],
            )?;
            if params.and_then(|params| params.get("all")) != Some(&Value::Bool(true)) {
                return Ok(());
            }
            named_array_objects(
                result,
                "files",
                &[("file", Kind::String), ("changed", Kind::Boolean)],
            )
        }
        "organizeFiles" => {
            fields(
                result,
                "organizeFiles",
                &[("files", Kind::Array), ("dryRun", Kind::Boolean)],
            )?;
            named_array_objects(
                result,
                "files",
                &[
                    ("from", Kind::String),
                    ("to", Kind::String),
                    ("renamed", Kind::Boolean),
                ],
            )
        }
        "tests.snapshot_capture" => fields(
            result,
            "tests.snapshot_capture",
            &[
                ("captured", Kind::Boolean),
                ("snapshotPath", Kind::String),
                ("sampleCount", Kind::Unsigned),
                ("codeunitId", Kind::Integer),
                ("methodName", Kind::String),
                ("bcVersion", Kind::String),
                ("testResult", Kind::Object),
            ],
        ),
        "tests.snapshot_validate" => fields(
            result,
            "tests.snapshot_validate",
            &[
                ("valid", Kind::Boolean),
                ("sampleCount", Kind::Unsigned),
                ("codeunitId", Kind::Integer),
                ("methodName", Kind::String),
                ("bcVersion", Kind::String),
            ],
        ),
        "tests.snapshot_replay" => {
            fields(
                result,
                "tests.snapshot_replay",
                &[
                    ("replayed", Kind::Boolean),
                    ("matched", Kind::Boolean),
                    ("divergences", Kind::Array),
                ],
            )?;
            validate_divergences(result)
        }
        "tests.snapshot_diff" => {
            fields(
                result,
                "tests.snapshot_diff",
                &[("divergences", Kind::Array)],
            )?;
            validate_divergences(result)
        }
        "tests.mutate" => validate_mutation(result),
        "search" => array_objects(
            result,
            "search",
            &[
                ("kind", Kind::String),
                ("id", Kind::Integer),
                ("name", Kind::String),
                ("package", Kind::String),
                ("source_availability", Kind::String),
            ],
        ),
        "source" => validate_source(params, result),
        "location" => validate_source_location(result),
        "events" => validate_events(result),
        "subscribers" => validate_subscribers(result),
        "eventSource" => validate_event_source(result),
        "composed" => fields(
            result,
            "composed",
            &[
                ("base", Kind::Object),
                ("extensions", Kind::Array),
                ("all_fields", Kind::Array),
                ("all_methods", Kind::Array),
            ],
        ),
        "packages" => array_objects(
            result,
            "packages",
            &[
                ("name", Kind::String),
                ("publisher", Kind::String),
                ("version", Kind::String),
                ("object_count", Kind::Unsigned),
                ("source_availability", Kind::Object),
            ],
        ),
        "generate" => fields(
            result,
            "generate",
            &[("code", Kind::String), ("kind", Kind::String)],
        ),
        "deps.graph" => validate_dependency_graph(params, result),
        "duplicates" => validate_duplicates(result),
        "fix.applicationArea" | "fix.tooltips" | "fix.dataClassification" => {
            validate_bulk_fix(result)
        }
        "tests.run" => validate_test_run(result),
        "tests.run_batch" | "tests.run_auto" => validate_test_run_batch(method, result),
        "tests.last_results" => validate_test_last_results(params, result),
        "entrypoints" => array_objects(
            result,
            method,
            &[
                ("type", Kind::String),
                ("object_name", Kind::String),
                ("name", Kind::String),
            ],
        ),
        "obsolete" => array_objects(
            result,
            method,
            &[
                ("kind", Kind::String),
                ("object", Kind::String),
                ("symbol", Kind::String),
                ("state", Kind::String),
            ],
        ),
        "obsoleteUsages" => array_objects(
            result,
            method,
            &[("file", Kind::String), ("message", Kind::String)],
        ),
        "packageDiff" => fields(
            result,
            method,
            &[
                ("totalChanges", Kind::Unsigned),
                ("breakingChanges", Kind::Unsigned),
                ("affectingWorkspace", Kind::Unsigned),
                ("changes", Kind::Array),
            ],
        ),
        "audit.dataClassification" => array_objects(
            result,
            method,
            &[
                ("table", Kind::String),
                ("field", Kind::String),
                ("classification", Kind::String),
                ("risk", Kind::String),
            ],
        ),
        "breaking" => array_objects(
            result,
            method,
            &[
                ("kind", Kind::String),
                ("object", Kind::String),
                ("objectKind", Kind::String),
                ("description", Kind::String),
                ("isBreaking", Kind::Boolean),
            ],
        ),
        "arch.lint" => array_objects(
            result,
            method,
            &[
                ("ruleId", Kind::String),
                ("message", Kind::String),
                ("object", Kind::String),
            ],
        ),
        "nativeCheck" => array_objects(
            result,
            method,
            &[
                ("code", Kind::String),
                ("severity", Kind::String),
                ("objectType", Kind::String),
                ("objectName", Kind::String),
                ("message", Kind::String),
            ],
        ),
        "upgrade" => array_objects(
            result,
            method,
            &[
                ("kind", Kind::String),
                ("object", Kind::String),
                ("description", Kind::String),
                ("migrationHint", Kind::String),
                ("severity", Kind::String),
            ],
        ),
        "object" | "byId" => array_objects(
            result,
            method,
            &[
                ("kind", Kind::String),
                ("id", Kind::Integer),
                ("name", Kind::String),
                ("package", Kind::String),
            ],
        ),
        "sqlPatterns" => array_objects(
            result,
            method,
            &[
                ("kind", Kind::String),
                ("message", Kind::String),
                ("object", Kind::String),
                ("procedure", Kind::String),
                ("line", Kind::Unsigned),
            ],
        ),
        "rules" => array_objects(
            result,
            method,
            &[
                ("code", Kind::String),
                ("severity", Kind::String),
                ("name", Kind::String),
                ("description", Kind::String),
            ],
        ),
        "errorCodes" => array_objects(
            result,
            method,
            &[("code", Kind::String), ("description", Kind::String)],
        ),
        "builtinTypes" => array_objects(
            result,
            method,
            &[("name", Kind::String), ("methods", Kind::Array)],
        ),
        "tests.discover" => validate_test_discovery(result),
        "insightStats" => fields(
            result,
            method,
            &[("nodes", Kind::Unsigned), ("edges", Kind::Unsigned)],
        ),
        // `mode` selects which of the remaining fields are present, so it is
        // the one field the formatter cannot do without.
        "freeIds" => fields(
            result,
            method,
            &[("mode", Kind::String), ("usedCount", Kind::Integer)],
        ),
        "xlf.generate" => validate_xlf_generate(result),
        "xlf.refresh" => fields(
            result,
            method,
            &[
                ("added", Kind::Array),
                ("changed", Kind::Array),
                ("removed", Kind::Array),
                ("preserved", Kind::Unsigned),
            ],
        ),
        "xlf.untranslated" => fields(
            result,
            method,
            &[("count", Kind::Unsigned), ("untranslated", Kind::Array)],
        )
        .and_then(|()| {
            named_array_objects(
                result,
                "untranslated",
                &[("id", Kind::String), ("source", Kind::String)],
            )
        }),
        "xlf.suggest" => fields(
            result,
            method,
            &[("count", Kind::Unsigned), ("suggestions", Kind::Array)],
        )
        .and_then(|()| {
            named_array_objects(
                result,
                "suggestions",
                &[
                    ("unit_id", Kind::String),
                    ("source", Kind::String),
                    ("suggested_translation", Kind::String),
                    ("confidence", Kind::Number),
                ],
            )
        }),
        "diag" => fields(result, method, &[]),
        "tests.coverage" => fields(
            result,
            method,
            &[("coverage", Kind::Array), ("untested", Kind::Array)],
        ),
        "tests.affected" => named_array_objects(
            result,
            "affected",
            &[
                ("codeunitName", Kind::String),
                ("codeunitId", Kind::Integer),
                ("methodName", Kind::String),
                ("line", Kind::Integer),
            ],
        ),
        "tests.classify" => named_array_objects(
            result,
            "classifications",
            &[
                ("codeunitId", Kind::Integer),
                ("codeunitName", Kind::String),
                ("methodName", Kind::String),
                ("decision", Kind::String),
                ("runsLocally", Kind::Boolean),
                ("execution", Kind::String),
                ("reasons", Kind::Array),
            ],
        ),
        "permissions.audit" => validate_permissions_audit(result),
        "deps" => fields(
            result,
            method,
            &[
                ("project", Kind::Object),
                ("explicit", Kind::Array),
                ("all", Kind::Array),
            ],
        ),
        _ => {
            return Err(format!(
                "no manual response contract is registered for '{method}'"
            ));
        }
    };
    validation
        .map_err(|reason| format!("daemon returned an invalid response for '{method}': {reason}"))
}

fn fields(value: &Value, label: &str, expected: &[(&str, Kind)]) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{label} must be an object"))?;
    for (name, kind) in expected {
        let field = object
            .get(*name)
            .ok_or_else(|| format!("{label} is missing required field '{name}'"))?;
        if !kind.matches(field) {
            return Err(format!(
                "{label}.{name} must be {}, got {}",
                kind.label(),
                type_name(field)
            ));
        }
    }
    Ok(())
}

fn array_objects(value: &Value, label: &str, expected: &[(&str, Kind)]) -> Result<(), String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("{label} must be an array"))?;
    for (index, item) in items.iter().enumerate() {
        fields(item, &format!("{label}[{index}]"), expected)?;
    }
    Ok(())
}

fn named_array_objects(
    value: &Value,
    field: &str,
    expected: &[(&str, Kind)],
) -> Result<(), String> {
    let items = value
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{field} must be an array"))?;
    for (index, item) in items.iter().enumerate() {
        fields(item, &format!("{field}[{index}]"), expected)?;
    }
    Ok(())
}

fn string_array(value: &Value, label: &str) -> Result<(), String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("{label} must be an array"))?;
    for (index, item) in items.iter().enumerate() {
        if !item.is_string() {
            return Err(format!("{label}[{index}] must be a string"));
        }
    }
    Ok(())
}

fn optional_kind(value: &Value, field: &str, kind: Kind, allow_null: bool) -> Result<(), String> {
    let Some(field_value) = value.get(field) else {
        return Ok(());
    };
    if allow_null && field_value.is_null() {
        return Ok(());
    }
    if kind.matches(field_value) {
        Ok(())
    } else {
        Err(format!("{field} must be {}", kind.label()))
    }
}

fn requested_command<'a>(params: Option<&'a Value>, method: &str) -> Result<&'a str, String> {
    params
        .and_then(|value| value.get("cmd"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{method} request has no string 'cmd' for response validation"))
}

fn validate_build(result: &Value) -> Result<(), String> {
    fields(
        result,
        "build",
        &[
            ("success", Kind::Boolean),
            ("diagnostics", Kind::Array),
            ("output", Kind::String),
            ("backend", Kind::String),
            ("validated", Kind::Boolean),
        ],
    )?;
    optional_kind(result, "appPath", Kind::String, true)?;
    optional_kind(result, "verificationLevel", Kind::String, true)?;
    named_array_objects(
        result,
        "diagnostics",
        &[
            ("file", Kind::String),
            ("line", Kind::Unsigned),
            ("column", Kind::Unsigned),
            ("severity", Kind::String),
            ("code", Kind::String),
            ("message", Kind::String),
        ],
    )
}

fn validate_debug(params: Option<&Value>, result: &Value) -> Result<(), String> {
    match requested_command(params, "debug")? {
        "start" => fields(
            result,
            "debug.start",
            &[("session", Kind::String), ("status", Kind::String)],
        ),
        "breakpoint" => {
            fields(result, "debug.breakpoint", &[("breakpoints", Kind::Array)])?;
            named_array_objects(
                result,
                "breakpoints",
                &[("line", Kind::Unsigned), ("verified", Kind::Boolean)],
            )
        }
        "state" => {
            fields(
                result,
                "debug.state",
                &[("sessionId", Kind::String), ("status", Kind::String)],
            )?;
            optional_kind(result, "location", Kind::Object, true)?;
            optional_kind(result, "variables", Kind::Array, false)
        }
        "eval" => fields(
            result,
            "debug.eval",
            &[("result", Kind::String), ("typeName", Kind::String)],
        ),
        "continue" | "step" => {
            fields(
                result,
                "debug state transition",
                &[("status", Kind::String)],
            )?;
            optional_kind(result, "location", Kind::Object, true)
        }
        "history" => {
            fields(result, "debug.history", &[("hits", Kind::Array)])?;
            named_array_objects(
                result,
                "hits",
                &[("seq", Kind::Unsigned), ("timestamp", Kind::String)],
            )
        }
        "stop" => fields(result, "debug.stop", &[("status", Kind::String)]),
        other => Err(format!("unsupported debug response command '{other}'")),
    }
}

fn validate_snapshot(params: Option<&Value>, result: &Value) -> Result<(), String> {
    match requested_command(params, "snapshot")? {
        "start" => {
            fields(
                result,
                "snapshot.start",
                &[
                    ("debuggingContext", Kind::String),
                    ("attachKind", Kind::String),
                    ("snappoints", Kind::Array),
                    ("warnings", Kind::Array),
                ],
            )?;
            named_array_objects(
                result,
                "snappoints",
                &[
                    ("objectType", Kind::String),
                    ("id", Kind::Integer),
                    ("line", Kind::Unsigned),
                    ("origin", Kind::String),
                ],
            )?;
            string_array_field(result, "warnings")
        }
        "status" => {
            fields(
                result,
                "snapshot.status",
                &[
                    ("debuggingContext", Kind::String),
                    ("status", Kind::String),
                    ("warnings", Kind::Array),
                ],
            )?;
            // The daemon sends null until the server has answered Started once
            // (SnapshotState::seconds_since_started), and the text printer reads
            // a missing value as 0. Journey finding journey-05.
            if result.get("secondsSinceStarted").is_none() {
                return Err(
                    "snapshot.status is missing required field 'secondsSinceStarted'".to_string(),
                );
            }
            optional_kind(result, "secondsSinceStarted", Kind::Unsigned, true)?;
            string_array_field(result, "warnings")
        }
        "finish" => {
            fields(
                result,
                "snapshot.finish",
                &[
                    ("debuggingContext", Kind::String),
                    ("bytes", Kind::Unsigned),
                    ("empty", Kind::Boolean),
                ],
            )?;
            optional_kind(result, "state", Kind::String, false)?;
            optional_kind(result, "zipPath", Kind::String, true)?;
            optional_kind(result, "cpuProfilePath", Kind::String, true)?;
            optional_kind(result, "message", Kind::String, false)?;
            optional_kind(result, "statusBeforeFinish", Kind::String, false)?;
            if result.get("empty").and_then(Value::as_bool) == Some(false)
                && !result.get("zipPath").is_some_and(Value::is_string)
            {
                return Err("snapshot.finish zipPath must be a string".to_string());
            }
            Ok(())
        }
        "list" => {
            fields(result, "snapshot.list", &[("sessions", Kind::Array)])?;
            named_array_objects(
                result,
                "sessions",
                &[
                    ("debuggingContext", Kind::String),
                    ("createdAt", Kind::Unsigned),
                ],
            )
        }
        "show" => {
            // Text by default, the stops array with --json.
            if result.get("stops").is_some() {
                fields(result, "snapshot.show", &[("stops", Kind::Array)])
            } else {
                fields(result, "snapshot.show", &[("text", Kind::String)])
            }
        }
        other => Err(format!("unsupported snapshot response command '{other}'")),
    }
}

/// `field` is an array of strings.
fn string_array_field(result: &Value, field: &str) -> Result<(), String> {
    match result.get(field) {
        Some(value) => string_array(value, field),
        None => Ok(()),
    }
}

fn validate_profiling(params: Option<&Value>, result: &Value) -> Result<(), String> {
    match requested_command(params, "profiling")? {
        "start" => fields(
            result,
            "profiling.start",
            &[("debuggingContext", Kind::String), ("status", Kind::String)],
        ),
        "status" => fields(
            result,
            "profiling.status",
            &[("debuggingContext", Kind::String), ("status", Kind::String)],
        ),
        "stop" => {
            fields(
                result,
                "profiling.stop",
                &[("debuggingContext", Kind::String), ("status", Kind::String)],
            )?;
            optional_kind(result, "zipPath", Kind::String, true)?;
            optional_kind(result, "profilePath", Kind::String, true)
        }
        "analyze" => {
            fields(
                result,
                "profiling.analyze",
                &[
                    ("state", Kind::String),
                    ("message", Kind::String),
                    ("durationMs", Kind::Number),
                    ("hotspots", Kind::Array),
                ],
            )?;
            optional_kind(result, "timingSource", Kind::String, true)?;
            named_array_objects(
                result,
                "hotspots",
                &[
                    ("procedure", Kind::String),
                    ("selfTimeMs", Kind::Number),
                    ("totalTimeMs", Kind::Number),
                    ("hitCount", Kind::Unsigned),
                ],
            )
        }
        other => Err(format!("unsupported profiling response command '{other}'")),
    }
}

fn validate_graph_export(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let format = params
        .and_then(|value| value.get("format"))
        .and_then(Value::as_str)
        .ok_or_else(|| "graphExport request has no string format".to_string())?;
    match format {
        "dot" => fields(
            result,
            "graphExport.dot",
            &[("format", Kind::String), ("content", Kind::String)],
        ),
        "json" => fields(
            result,
            "graphExport.json",
            &[("nodes", Kind::Array), ("edges", Kind::Array)],
        ),
        other => Err(format!("unsupported graphExport format '{other}'")),
    }
}

fn validate_table_impact(result: &Value) -> Result<(), String> {
    fields(
        result,
        "tableImpact",
        &[
            ("tableName", Kind::String),
            ("objects", Kind::Array),
            ("totalImpacts", Kind::Unsigned),
        ],
    )?;
    let objects = result
        .get("objects")
        .ok_or_else(|| "tableImpact is missing required field 'objects'".to_string())?
        .as_array()
        .ok_or_else(|| "tableImpact.objects must be an array".to_string())?;
    for (index, object) in objects.iter().enumerate() {
        fields(
            object,
            &format!("tableImpact.objects[{index}]"),
            &[
                ("objectKind", Kind::String),
                ("objectName", Kind::String),
                ("impacts", Kind::Array),
            ],
        )?;
        named_array_objects(
            object,
            "impacts",
            &[("operation", Kind::String), ("locationHint", Kind::String)],
        )?;
    }
    Ok(())
}

fn validate_trace_chain(result: &Value) -> Result<(), String> {
    fields(
        result,
        "traceChain",
        &[
            ("publisherObject", Kind::String),
            ("chains", Kind::Array),
            ("nodesVisited", Kind::Unsigned),
        ],
    )?;
    let chains = result
        .get("chains")
        .ok_or_else(|| "traceChain is missing required field 'chains'".to_string())?
        .as_array()
        .ok_or_else(|| "traceChain.chains must be an array".to_string())?;
    for (index, node) in chains.iter().enumerate() {
        validate_chain_node(node, &format!("traceChain.chains[{index}]"))?;
    }
    Ok(())
}

fn validate_chain_node(node: &Value, label: &str) -> Result<(), String> {
    fields(
        node,
        label,
        &[
            ("edgeKind", Kind::String),
            ("nodeType", Kind::String),
            ("name", Kind::String),
            ("object", Kind::String),
            ("cycle", Kind::Boolean),
            ("children", Kind::Array),
        ],
    )?;
    let children = node
        .get("children")
        .ok_or_else(|| format!("{label} is missing required field 'children'"))?
        .as_array()
        .ok_or_else(|| format!("{label}.children must be an array"))?;
    for (index, child) in children.iter().enumerate() {
        validate_chain_node(child, &format!("{label}.children[{index}]"))?;
    }
    Ok(())
}

fn validate_event_map(result: &Value) -> Result<(), String> {
    fields(
        result,
        "eventMap",
        &[
            ("events", Kind::Array),
            ("orphanSubscribers", Kind::Array),
            ("totalEvents", Kind::Unsigned),
        ],
    )?;
    named_array_objects(
        result,
        "events",
        &[
            ("eventName", Kind::String),
            ("publisher", Kind::Object),
            ("subscriberCount", Kind::Unsigned),
            ("subscribers", Kind::Array),
        ],
    )?;
    named_array_objects(
        result,
        "orphanSubscribers",
        &[
            ("objectName", Kind::String),
            ("methodName", Kind::String),
            ("targetObject", Kind::String),
            ("targetEvent", Kind::String),
        ],
    )
}

fn validate_suggest_event(result: &Value) -> Result<(), String> {
    fields(
        result,
        "suggestEvent",
        &[
            ("integrationPoints", Kind::Array),
            ("partial", Kind::Boolean),
        ],
    )?;
    named_array_objects(
        result,
        "integrationPoints",
        &[
            ("event", Kind::String),
            ("object", Kind::String),
            ("eventType", Kind::String),
            ("example", Kind::String),
            ("params", Kind::Array),
        ],
    )
}

fn validate_setup(result: &Value) -> Result<(), String> {
    fields(
        result,
        "setup",
        &[
            ("altoolInstalled", Kind::Boolean),
            ("indexedSymbols", Kind::Unsigned),
            ("workspaceFiles", Kind::Unsigned),
        ],
    )?;
    optional_kind(result, "dotnetVersion", Kind::String, true)?;
    optional_kind(result, "toolchain", Kind::Object, true)?;
    optional_kind(result, "project", Kind::Object, true)
}

fn validate_download_symbols(result: &Value) -> Result<(), String> {
    fields(
        result,
        "downloadSymbols",
        &[
            ("source", Kind::String),
            ("downloaded", Kind::Unsigned),
            ("skipped", Kind::Unsigned),
            ("failed", Kind::Unsigned),
            ("results", Kind::Array),
        ],
    )?;
    named_array_objects(
        result,
        "results",
        &[("name", Kind::String), ("status", Kind::String)],
    )
}

/// `source` answers with one of two shapes. `listProcedures` returns an
/// object's members without bodies, so there is no `code` to check; the
/// ordinary lookup returns the source itself.
fn validate_source(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let list_procedures = params
        .and_then(|value| value.get("listProcedures"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if list_procedures {
        fields(
            result,
            "source --list-procedures",
            &[
                ("source_availability", Kind::String),
                ("members", Kind::Array),
                ("total", Kind::Unsigned),
            ],
        )?;
        return named_array_objects(
            result,
            "members",
            &[
                ("name", Kind::String),
                ("kind", Kind::String),
                ("signature", Kind::String),
                ("startLine", Kind::Unsigned),
                ("endLine", Kind::Unsigned),
            ],
        );
    }
    fields(
        result,
        "source",
        &[
            ("source_availability", Kind::String),
            ("code", Kind::String),
        ],
    )
}

fn validate_lint(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let per_file = params.is_some_and(|params| {
        params.get("all").and_then(Value::as_bool) == Some(true)
            || params.get("directory").is_some()
    });
    if per_file {
        array_objects(
            result,
            "lint --all",
            &[("file", Kind::String), ("diagnostics", Kind::Array)],
        )?;
        let files = result
            .as_array()
            .ok_or_else(|| "lint --all must be an array".to_string())?;
        for (index, file) in files.iter().enumerate() {
            let diagnostics = file
                .get("diagnostics")
                .ok_or_else(|| format!("lint[{index}] is missing required field 'diagnostics'"))?;
            validate_diagnostics(diagnostics, &format!("lint[{index}].diagnostics"))?;
        }
        Ok(())
    } else {
        validate_diagnostics(result, "lint")
    }
}

fn validate_diagnostics(value: &Value, label: &str) -> Result<(), String> {
    array_objects(
        value,
        label,
        &[
            ("code", Kind::String),
            ("message", Kind::String),
            ("severity", Kind::String),
            ("line", Kind::Unsigned),
            ("column", Kind::Unsigned),
        ],
    )
}

fn validate_format(params: Option<&Value>, result: &Value) -> Result<(), String> {
    fields(result, "format", &[("changed", Kind::Boolean)])?;
    let check = params
        .and_then(|value| value.get("check"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if check {
        Ok(())
    } else {
        fields(result, "format", &[("formatted", Kind::String)])
    }
}

fn validate_locations_or_null(result: &Value, label: &str) -> Result<(), String> {
    if result.is_null() {
        return Ok(());
    }
    if result.is_array() {
        validate_location_array(result, label)
    } else {
        validate_location(result, label)
    }
}

fn validate_location_array(result: &Value, label: &str) -> Result<(), String> {
    let locations = result
        .as_array()
        .ok_or_else(|| format!("{label} must be an array of locations"))?;
    for (index, location) in locations.iter().enumerate() {
        validate_location(location, &format!("{label}[{index}]"))?;
    }
    Ok(())
}

fn validate_location(value: &Value, label: &str) -> Result<(), String> {
    fields(
        value,
        label,
        &[("uri", Kind::String), ("range", Kind::Object)],
    )?;
    validate_range(&value["range"], &format!("{label}.range"))
}

fn validate_range(value: &Value, label: &str) -> Result<(), String> {
    fields(
        value,
        label,
        &[("start", Kind::Object), ("end", Kind::Object)],
    )?;
    for point in ["start", "end"] {
        fields(
            &value[point],
            &format!("{label}.{point}"),
            &[("line", Kind::Unsigned), ("character", Kind::Unsigned)],
        )?;
    }
    Ok(())
}

fn validate_workspace_edit_or_null(result: &Value) -> Result<(), String> {
    if result.is_null() {
        return Ok(());
    }
    fields(result, "rename", &[("changes", Kind::Object)])?;
    let changes = result
        .get("changes")
        .ok_or_else(|| "rename is missing required field 'changes'".to_string())?
        .as_object()
        .ok_or_else(|| "rename.changes must be an object".to_string())?;
    for (uri, edits) in changes {
        let edits = edits
            .as_array()
            .ok_or_else(|| format!("rename.changes[{uri:?}] must be an array"))?;
        for (index, edit) in edits.iter().enumerate() {
            fields(
                edit,
                &format!("rename.changes[{uri:?}][{index}]"),
                &[("range", Kind::Object), ("newText", Kind::String)],
            )?;
            validate_range(
                &edit["range"],
                &format!("rename.changes[{uri:?}][{index}].range"),
            )?;
        }
    }
    Ok(())
}

fn validate_authenticate(params: Option<&Value>, result: &Value) -> Result<(), String> {
    match requested_command(params, "authenticate")? {
        "status" => {
            fields(result, "authenticate.status", &[("tenants", Kind::Array)])?;
            named_array_objects(
                result,
                "tenants",
                &[("tenant", Kind::String), ("authenticated", Kind::Boolean)],
            )
        }
        "clear" => fields(result, "authenticate.clear", &[("cleared", Kind::Unsigned)]),
        "login" => fields(
            result,
            "authenticate.login",
            &[
                ("status", Kind::String),
                ("tenant", Kind::String),
                ("messages", Kind::Array),
            ],
        ),
        other => Err(format!(
            "unsupported authenticate response command '{other}'"
        )),
    }
}

fn validate_metrics(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let all = params
        .and_then(|value| value.get("all"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if all {
        array_objects(
            result,
            "metrics --all",
            &[("file", Kind::String), ("hotspots", Kind::Array)],
        )
    } else {
        fields(
            result,
            "metrics",
            &[
                ("procedures", Kind::Array),
                ("hotspots", Kind::Array),
                ("thresholdCyclomatic", Kind::Unsigned),
                ("thresholdCognitive", Kind::Unsigned),
            ],
        )
    }
}

fn validate_divergences(result: &Value) -> Result<(), String> {
    named_array_objects(
        result,
        "divergences",
        &[
            ("breakpoint_id", Kind::Unsigned),
            ("iteration", Kind::Unsigned),
            ("field_path", Kind::String),
        ],
    )
}

fn validate_mutation(result: &Value) -> Result<(), String> {
    fields(
        result,
        "tests.mutate",
        &[
            ("killed", Kind::Unsigned),
            ("survived", Kind::Unsigned),
            ("errored", Kind::Unsigned),
            ("variants", Kind::Array),
            ("unscored", Kind::Unsigned),
        ],
    )?;
    optional_kind(result, "baselineFailed", Kind::Array, false)?;
    optional_kind(result, "mutationScore", Kind::Number, true)
}

fn validate_events(result: &Value) -> Result<(), String> {
    array_objects(
        result,
        "events",
        &[
            ("objectKind", Kind::String),
            ("objectName", Kind::String),
            ("methodName", Kind::String),
            ("eventType", Kind::String),
            ("parameters", Kind::Array),
        ],
    )
}

fn validate_source_location(result: &Value) -> Result<(), String> {
    fields(
        result,
        "location",
        &[
            ("path", Kind::String),
            ("line", Kind::Unsigned),
            ("source_availability", Kind::String),
        ],
    )?;
    optional_kind(result, "virtual", Kind::Boolean, false)
}

fn validate_subscribers(result: &Value) -> Result<(), String> {
    array_objects(
        result,
        "subscribers",
        &[
            ("objectName", Kind::String),
            ("methodName", Kind::String),
            ("targetObjectType", Kind::String),
            ("targetObjectName", Kind::String),
            ("targetEventName", Kind::String),
        ],
    )
}

fn validate_event_source(result: &Value) -> Result<(), String> {
    fields(
        result,
        "eventSource",
        &[
            ("targetKind", Kind::String),
            ("targetObject", Kind::String),
            ("targetEvent", Kind::String),
            ("sourceAvailability", Kind::String),
        ],
    )?;
    optional_kind(result, "path", Kind::String, true)?;
    optional_kind(result, "line", Kind::Unsigned, true)?;
    optional_kind(result, "signature", Kind::String, true)?;
    optional_kind(result, "note", Kind::String, true)
}

fn validate_dependency_graph(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let format = params
        .and_then(|value| value.get("format"))
        .and_then(Value::as_str)
        .ok_or_else(|| "deps.graph request has no string format".to_string())?;
    match format {
        "dot" => {
            fields(result, "deps.graph dot", &[("format", Kind::String)])?;
            if result.get("content").is_some_and(Value::is_string)
                || result.get("dot").is_some_and(Value::is_string)
            {
                Ok(())
            } else {
                Err("deps.graph dot response requires string 'content' or 'dot'".to_string())
            }
        }
        "json" => fields(
            result,
            "deps.graph json",
            &[("nodes", Kind::Array), ("edges", Kind::Array)],
        ),
        other => Err(format!("unsupported deps.graph format '{other}'")),
    }
}

fn validate_duplicates(result: &Value) -> Result<(), String> {
    array_objects(
        result,
        "duplicates",
        &[
            ("similarity", Kind::Number),
            ("first", Kind::Object),
            ("second", Kind::Object),
        ],
    )
}

fn validate_bulk_fix(result: &Value) -> Result<(), String> {
    fields(
        result,
        "bulk fix",
        &[
            ("modifiedFiles", Kind::Array),
            ("changesCount", Kind::Unsigned),
            ("dryRun", Kind::Boolean),
        ],
    )?;
    let modified_files = result
        .get("modifiedFiles")
        .ok_or_else(|| "bulk fix is missing required field 'modifiedFiles'".to_string())?;
    string_array(modified_files, "modifiedFiles")
}

fn validate_test_run(result: &Value) -> Result<(), String> {
    fields(result, "tests.run", &[("result", Kind::Object)])?;
    let run = &result["result"];
    fields(
        run,
        "tests.run.result",
        &[
            ("name", Kind::String),
            ("total", Kind::Unsigned),
            ("passed", Kind::Unsigned),
            ("failed", Kind::Unsigned),
            ("skipped", Kind::Unsigned),
            ("methods", Kind::Array),
        ],
    )?;
    validate_test_method_results(run, "tests.run.result")
}

fn validate_test_run_batch(method: &str, result: &Value) -> Result<(), String> {
    fields(
        result,
        method,
        &[
            ("summaries", Kind::Array),
            ("routing", Kind::Array),
            ("totals", Kind::Object),
        ],
    )?;
    named_array_objects(
        result,
        "summaries",
        &[
            ("name", Kind::String),
            ("id", Kind::Integer),
            ("methods", Kind::Array),
            ("total", Kind::Unsigned),
            ("passed", Kind::Unsigned),
            ("failed", Kind::Unsigned),
            ("skipped", Kind::Unsigned),
        ],
    )?;
    for (index, summary) in result["summaries"]
        .as_array()
        .ok_or_else(|| format!("{method}.summaries must be an array"))?
        .iter()
        .enumerate()
    {
        validate_test_method_results(summary, &format!("{method}.summaries[{index}]"))?;
    }
    validate_test_routing(result, method)?;
    fields(
        &result["totals"],
        &format!("{method}.totals"),
        &[
            ("total", Kind::Unsigned),
            ("passed", Kind::Unsigned),
            ("failed", Kind::Unsigned),
            ("skipped", Kind::Unsigned),
        ],
    )
}

fn validate_test_method_results(container: &Value, label: &str) -> Result<(), String> {
    let methods = container
        .get("methods")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label}.methods must be an array"))?;
    for (index, method) in methods.iter().enumerate() {
        let item_label = format!("{label}.methods[{index}]");
        fields(
            method,
            &item_label,
            &[("name", Kind::String), ("status", Kind::String)],
        )?;
        validate_test_status(&method["status"], &format!("{item_label}.status"))?;
        optional_kind(method, "durationMs", Kind::Unsigned, true)?;
        optional_kind(method, "error", Kind::String, true)?;
    }
    Ok(())
}

fn validate_test_routing(result: &Value, method: &str) -> Result<(), String> {
    let routing = result
        .get("routing")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{method}.routing must be an array"))?;
    for (index, route) in routing.iter().enumerate() {
        let label = format!("{method}.routing[{index}]");
        fields(
            route,
            &label,
            &[
                ("codeunitId", Kind::Integer),
                ("codeunitName", Kind::String),
                ("decision", Kind::String),
                ("runsLocally", Kind::Boolean),
                ("execution", Kind::String),
                ("reasons", Kind::Array),
            ],
        )?;
        let method_name = route
            .get("methodName")
            .ok_or_else(|| format!("{label} is missing required field 'methodName'"))?;
        if !method_name.is_null() && !method_name.is_string() {
            return Err(format!("{label}.methodName must be a string or null"));
        }
        optional_kind(route, "classifiedDecision", Kind::String, true)?;
        let reasons = route["reasons"]
            .as_array()
            .ok_or_else(|| format!("{label}.reasons must be an array"))?;
        for (reason_index, reason) in reasons.iter().enumerate() {
            let reason_label = format!("{label}.reasons[{reason_index}]");
            fields(reason, &reason_label, &[("message", Kind::String)])?;
            optional_kind(reason, "file", Kind::String, true)?;
            optional_kind(reason, "line", Kind::Unsigned, true)?;
        }
    }
    Ok(())
}

fn validate_test_last_results(params: Option<&Value>, result: &Value) -> Result<(), String> {
    let specific = params.and_then(|value| value.get("methodName")).is_some();
    if specific {
        let last = result.get("lastResult").ok_or_else(|| {
            "tests.last_results is missing required field 'lastResult'".to_string()
        })?;
        if last.is_null() {
            return Ok(());
        }
        return validate_test_history_record(last, "tests.last_results.lastResult");
    }

    fields(result, "tests.last_results", &[("results", Kind::Array)])?;
    for (index, record) in result["results"]
        .as_array()
        .ok_or_else(|| "tests.last_results.results must be an array".to_string())?
        .iter()
        .enumerate()
    {
        validate_test_history_record(record, &format!("tests.last_results.results[{index}]"))?;
    }
    Ok(())
}

fn validate_test_history_record(record: &Value, label: &str) -> Result<(), String> {
    fields(
        record,
        label,
        &[
            ("timestamp", Kind::Unsigned),
            ("codeunitId", Kind::Integer),
            ("codeunitName", Kind::String),
            ("methodName", Kind::String),
            ("status", Kind::String),
        ],
    )?;
    validate_test_status(&record["status"], &format!("{label}.status"))?;
    optional_kind(record, "durationMs", Kind::Unsigned, false)?;
    optional_kind(record, "error", Kind::String, false)
}

fn validate_test_status(value: &Value, label: &str) -> Result<(), String> {
    match value.as_str() {
        Some("pass" | "fail" | "skip") => Ok(()),
        Some(status) => Err(format!(
            "{label} must be one of 'pass', 'fail', or 'skip', got {status:?}"
        )),
        None => Err(format!("{label} must be a string")),
    }
}

fn validate_test_discovery(result: &Value) -> Result<(), String> {
    array_objects(
        result,
        "tests.discover",
        &[
            ("name", Kind::String),
            ("id", Kind::Integer),
            ("file", Kind::String),
            ("tests", Kind::Array),
            ("testInitializers", Kind::Array),
            ("testCleanups", Kind::Array),
        ],
    )?;
    for (index, codeunit) in result.as_array().into_iter().flatten().enumerate() {
        for field in ["tests", "testInitializers", "testCleanups"] {
            array_objects(
                &codeunit[field],
                &format!("tests.discover[{index}].{field}"),
                &[
                    ("name", Kind::String),
                    ("line", Kind::Unsigned),
                    ("handlerFunctions", Kind::Array),
                ],
            )?;
        }
    }
    Ok(())
}

fn validate_xlf_generate(result: &Value) -> Result<(), String> {
    fields(result, "xlf.generate", &[("units", Kind::Unsigned)])?;
    match result.get("path") {
        Some(path) if path.is_null() || path.is_string() => Ok(()),
        Some(path) => Err(format!(
            "xlf.generate.path must be a string or null, got {}",
            type_name(path)
        )),
        None => Err("xlf.generate is missing required field 'path'".to_string()),
    }
}

fn validate_permissions_audit(result: &Value) -> Result<(), String> {
    // `parseIssues` carries the clauses the audit could not read. A consumer
    // that does not look at it calls a set clean when the clause took no part
    // in any check.
    fields(
        result,
        "permissions.audit",
        &[
            ("coverage", Kind::Array),
            ("overBroad", Kind::Array),
            ("overGrantedRights", Kind::Array),
            ("parseIssues", Kind::Array),
        ],
    )?;
    named_array_objects(
        result,
        "coverage",
        &[
            ("kind", Kind::String),
            ("id", Kind::Integer),
            ("name", Kind::String),
            ("covered", Kind::Boolean),
            ("coveredBy", Kind::Array),
        ],
    )?;
    named_array_objects(
        result,
        "overBroad",
        &[
            ("permissionSet", Kind::String),
            ("objectType", Kind::String),
            ("object", Kind::String),
            ("rights", Kind::String),
            ("reason", Kind::String),
        ],
    )?;
    named_array_objects(
        result,
        "overGrantedRights",
        &[
            ("permissionSet", Kind::String),
            ("objectType", Kind::String),
            ("object", Kind::String),
            ("grantedRights", Kind::String),
            ("overGranted", Kind::String),
            ("observedRights", Kind::String),
            ("reason", Kind::String),
        ],
    )?;
    named_array_objects(
        result,
        "parseIssues",
        &[
            ("permissionSet", Kind::String),
            ("file", Kind::String),
            ("clause", Kind::Integer),
            ("text", Kind::String),
            ("reason", Kind::String),
        ],
    )
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::validate;

    /// Daemon answer to `snapshot status` for a session that has not started,
    /// recorded from the CDX Sandbox (journey-05).
    #[test]
    fn snapshot_status_accepts_the_recorded_not_started_answer() {
        let recorded: serde_json::Value = serde_json::from_str(
            r#"{"cmd": "status", "debuggingContext": "7d420378-9356-42d6-81b3-9b6b5f52dbbe",
            "status": "Initialized", "secondsSinceStarted": null, "warnings": []}"#,
        )
        .unwrap();
        let params = serde_json::json!({ "cmd": "status" });
        assert!(validate("snapshot", Some(&params), &recorded).is_ok());
    }

    #[test]
    fn snapshot_responses_follow_the_daemon_shapes() {
        let ok = |cmd: &str, value: serde_json::Value| {
            let params = serde_json::json!({ "cmd": cmd });
            validate("snapshot", Some(&params), &value)
        };
        assert!(
            ok(
                "start",
                serde_json::json!({
                    "debuggingContext": "c", "attachKind": "UserSession",
                    "snappoints": [{"objectType": "Codeunit", "id": 1, "line": 2,
                        "condition": null, "origin": "object id"}],
                    "warnings": []
                })
            )
            .is_ok()
        );
        assert!(
            ok(
                "status",
                serde_json::json!({"debuggingContext": "c", "status": "Started",
                "secondsSinceStarted": 3, "warnings": ["w"]})
            )
            .is_ok()
        );
        assert!(
            ok(
                "finish",
                serde_json::json!({"debuggingContext": "c", "zipPath": "/p/c.zip", "bytes": 5,
                "cpuProfilePath": null, "empty": false})
            )
            .is_ok()
        );
        assert!(
            ok(
                "finish",
                serde_json::json!({"debuggingContext": "c", "zipPath": null, "bytes": 0,
                "cpuProfilePath": null, "empty": true, "message": "none"})
            )
            .is_ok()
        );
        assert!(
            ok(
                "list",
                serde_json::json!({"sessions": [
            {"debuggingContext": "c", "createdAt": 1}]})
            )
            .is_ok()
        );
        assert!(ok("show", serde_json::json!({"text": "== Stop 1"})).is_ok());
        assert!(ok("show", serde_json::json!({"stops": []})).is_ok());

        // Wrong shapes and the removed download command are refused.
        assert!(
            ok(
                "start",
                serde_json::json!({"snapshotId": "x", "status": "ok"})
            )
            .is_err()
        );
        assert!(
            ok(
                "status",
                serde_json::json!({"debuggingContext": "c", "status": "Started",
                "secondsSinceStarted": "3", "warnings": []})
            )
            .is_err()
        );
        assert!(
            ok(
                "status",
                serde_json::json!({"debuggingContext": "c", "status": "Started", "warnings": []})
            )
            .is_err()
        );
        assert!(
            ok(
                "finish",
                serde_json::json!({"debuggingContext": "c", "zipPath": null, "bytes": 5,
                "empty": false})
            )
            .is_err()
        );
        assert!(ok("download", serde_json::json!({"path": "p", "status": "ok"})).is_err());
    }

    #[test]
    fn clean_looking_defaults_are_not_valid_manual_responses() {
        for (method, params, value) in [
            (
                "format",
                serde_json::json!({"check": true}),
                serde_json::json!({}),
            ),
            ("parse", serde_json::json!({}), serde_json::json!({})),
            (
                "tests.run",
                serde_json::json!({}),
                serde_json::json!({"result": null}),
            ),
            (
                "debug",
                serde_json::json!({"cmd": "state"}),
                serde_json::json!({"status": "stopped"}),
            ),
        ] {
            assert!(
                validate(method, Some(&params), &value).is_err(),
                "{method} unexpectedly accepted {value}"
            );
        }
    }

    #[test]
    fn daemon_folding_and_semantic_token_shapes_are_accepted_exactly() {
        let folding = serde_json::json!([{
            "startLine": 1,
            "startCharacter": null,
            "endLine": 4,
            "endCharacter": null,
            "kind": "region"
        }]);
        assert!(validate("foldingRanges", None, &folding).is_ok());
        assert!(
            validate(
                "foldingRanges",
                None,
                &serde_json::json!([{"start_line": 1, "end_line": 4}])
            )
            .is_err(),
            "the Rust field names are not the wire shape"
        );

        let tokens = serde_json::json!([{
            "deltaLine": 0,
            "deltaStart": 0,
            "length": 8,
            "tokenType": 15,
            "tokenModifiers": 0
        }]);
        assert!(validate("semanticTokens", None, &tokens).is_ok());
        assert!(
            validate("semanticTokens", None, &serde_json::json!({"data": []})).is_err(),
            "semantic token validation must match the daemon's readable token array"
        );
    }

    #[test]
    fn daemon_shutdown_acknowledgement_is_typed_and_not_a_legacy_scalar() {
        assert!(
            validate(
                "shutdown",
                None,
                &serde_json::json!({"shutdownRequested": true})
            )
            .is_ok()
        );
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!("ok"),
            serde_json::json!({}),
            serde_json::json!({"shutdownRequested": "true"}),
        ] {
            assert!(
                validate("shutdown", None, &invalid).is_err(),
                "shutdown unexpectedly accepted {invalid}"
            );
        }
    }
}
