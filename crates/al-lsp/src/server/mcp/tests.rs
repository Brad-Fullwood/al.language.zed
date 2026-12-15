use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

#[test]
fn a_search_from_an_agent_returns_summaries_unless_it_asks_for_members() {
    let defaulted = apply_agent_defaults("search", serde_json::json!({ "query": "Customer" }));
    assert_eq!(defaulted["summary"], true);
    let explicit = apply_agent_defaults(
        "search",
        serde_json::json!({ "query": "Customer", "summary": false }),
    );
    assert_eq!(explicit["summary"], false);
    let other = apply_agent_defaults("object", serde_json::json!({ "name": "Customer" }));
    assert!(other.get("summary").is_none());
}

fn ws() -> Arc<Workspace> {
    Arc::new(Workspace::new())
}

async fn install_project(ws: &Workspace, root: &std::path::Path, application: Option<&str>) {
    *ws.project.write().await = Some(al_project::project::AlProject {
        root: root.to_path_buf(),
        app_json: al_project::project::AppManifest {
            id: "00000000-0000-0000-0000-000000000001".to_string(),
            name: "MCP Test".to_string(),
            publisher: "Test".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: Vec::new(),
            application: application.map(str::to_string),
            platform: None,
            runtime: None,
        },
        packages_dir: root.join(".alpackages"),
        packages: Vec::new(),
        server_configs: Vec::new(),
        launch_config_error: None,
    });
}

#[tokio::test]
async fn initialize_reports_tools_capability_and_server_info() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(resp["result"]["serverInfo"]["name"], "al-lsp");
    assert!(resp["result"]["capabilities"]["tools"].is_object());
    assert!(resp["result"]["instructions"]
        .as_str()
        .is_some_and(|instructions| instructions.contains("named tools")));
}

#[tokio::test]
async fn initialize_honors_the_supported_legacy_protocol_version() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"initialize",
            "params":{"protocolVersion": LEGACY_MCP_PROTOCOL_VERSION}
        }),
    )
    .await
    .expect("response");
    assert_eq!(
        resp["result"]["protocolVersion"],
        LEGACY_MCP_PROTOCOL_VERSION
    );
}

#[tokio::test]
async fn tools_list_exposes_the_registry_and_complete_dispatch_bridge() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await
    .expect("response");
    let list = resp["result"]["tools"].as_array().expect("tools array");
    assert_eq!(list.len(), tools().len());
    let names: Vec<&str> = list.iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "al_call",
        "al_debug",
        "al_snapshot",
        "al_build",
        "al_symbolsearch",
        "al_getdiagnostics",
        "al_deadcode",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    let debug = list
        .iter()
        .find(|tool| tool["name"] == "al_debug")
        .expect("al_debug definition");
    let commands = debug["inputSchema"]["properties"]["cmd"]["enum"]
        .as_array()
        .expect("al_debug cmd enum");
    for command in [
        "start",
        "breakpoint",
        "state",
        "stack",
        "variables",
        "globals",
        "expand",
        "eval",
        "continue",
        "step",
        "history",
        "stop",
    ] {
        assert!(
            commands.iter().any(|value| value == command),
            "al_debug schema missing {command}"
        );
    }
    let debug_properties = debug["inputSchema"]["properties"]
        .as_object()
        .expect("al_debug properties");
    for property in [
        "tenant",
        "environmentName",
        "server",
        "accessToken",
        "frameId",
        "path",
        "forget",
    ] {
        assert!(
            debug_properties.contains_key(property),
            "al_debug schema missing {property}"
        );
    }
    // `debug start` refuses both, so the schema does not offer them.
    for property in ["breakOnNext", "sessionId"] {
        assert!(
            !debug_properties.contains_key(property),
            "al_debug schema offers {property}"
        );
    }
    for t in list {
        assert!(
            t["inputSchema"]["type"] == "object",
            "schema for {}",
            t["name"]
        );
        assert_eq!(t["outputSchema"]["type"], "object");
    }
    let runtests = resp["result"]["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["name"] == "al_runtests"))
        .expect("al_runtests definition");
    assert!(
        runtests["outputSchema"]["properties"]["result"]["properties"]["routing"].is_object(),
        "al_runtests must advertise its per-test routing result: {runtests}"
    );
    let search = resp["result"]["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["name"] == "al_symbolsearch"))
        .expect("al_symbolsearch definition");
    // A list tool advertises the projection envelope, not a bare array:
    // MCP calls carry a default `limit`, so `total` and `truncated` are
    // always part of the answer.
    let search_result = &search["outputSchema"]["properties"]["result"];
    assert_eq!(search_result["type"], "object");
    assert_eq!(search_result["properties"]["items"]["type"], "array");
    for counter in ["total", "returned", "offset"] {
        assert_eq!(
            search_result["properties"][counter]["type"], "integer",
            "a list tool must advertise {counter}: {search_result}"
        );
    }
    assert_eq!(search_result["properties"]["truncated"]["type"], "boolean");
}

/// End-to-end through the shared dispatcher: a workspace object must be
/// findable via the al_symbolsearch tool.
#[tokio::test(flavor = "multi_thread")]
async fn tools_call_symbolsearch_finds_workspace_objects() {
    let ws = ws();
    ws.file_index.add_file(
        std::path::PathBuf::from("/proj/src/HelloWorld.al"),
        "codeunit 50100 \"Hello World\"\n{\n}\n".to_string(),
    );
    let resp = handle_mcp_message(
        &ws,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params": {"name": "al_symbolsearch", "arguments": {"query": "Hello"}}
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
    assert_eq!(resp["result"]["structuredContent"]["success"], true);
    assert_eq!(
        resp["result"]["structuredContent"]["tool"],
        "al_symbolsearch"
    );
    // MCP calls carry a default `limit`, so a list arrives as the
    // projection envelope rather than a bare array.
    assert!(
        resp["result"]["structuredContent"]["result"]["items"].is_array(),
        "structured result must preserve the daemon JSON: {resp}"
    );
    assert_eq!(resp["result"]["structuredContent"]["result"]["total"], 1);
    assert_eq!(
        resp["result"]["structuredContent"]["result"]["truncated"],
        false
    );
    validate_schema_value(
        &resp["result"]["structuredContent"]["result"],
        &result_schema("al_symbolsearch"),
        "result",
    )
    .expect("symbol search output must match its advertised result schema");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    assert!(text.contains("Hello World"), "search must find it: {text}");
}

/// The allocator's whole point is one call that an agent can read inline,
/// so the tool call is pinned against the fixture project end to end.
#[tokio::test(flavor = "multi_thread")]
async fn tools_call_freeids_returns_the_next_free_id_for_a_kind() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../al-test-harness/data/test_al_project");
    let workspace = ws();
    al_workspace::initialize_core_workspace(&workspace, &root)
        .await
        .expect("fixture project must initialize");

    let resp = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":31,"method":"tools/call",
            "params": {"name": "al_freeids", "arguments": {"kind": "table"}}
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
    let result = &resp["result"]["structuredContent"]["result"];
    assert_eq!(result["nextFree"].as_i64(), Some(50101), "{result}");
    validate_schema_value(result, &result_schema("al_freeids"), "result")
        .expect("free-ids output must match its advertised result schema");

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    assert!(
        text.len() < 400,
        "an agent must be able to read this inline: {} bytes, {text}",
        text.len()
    );
}

/// A result computed while a source file is missing says so in a diagnostic
/// and in a second text block. The first block stays the JSON of the result.
#[tokio::test(flavor = "multi_thread")]
async fn tools_call_names_the_files_missing_from_the_index() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P","version":"1.0.0.0"}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("Good.al"), "codeunit 50100 Good { }").unwrap();
    std::fs::write(dir.path().join("Bad.al"), b"codeunit 50101 Bad { } // \xff").unwrap();
    let workspace = ws();
    al_workspace::initialize_core_workspace(&workspace, dir.path())
        .await
        .unwrap();
    let call = |name: &'static str, arguments: serde_json::Value| {
        let workspace = Arc::clone(&workspace);
        async move {
            handle_mcp_message(
                &workspace,
                &Notify::new(),
                serde_json::json!({
                    "jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params": {"name": name, "arguments": arguments}
                }),
            )
            .await
            .expect("response")["result"]
                .clone()
        }
    };

    for (name, arguments) in [
        ("al_symbolsearch", serde_json::json!({"query": "Good"})),
        (
            "al_call",
            serde_json::json!({"method": "search", "params": {"query": "Good"}}),
        ),
    ] {
        let result = call(name, arguments.clone()).await;
        let structured = &result["structuredContent"];
        validate_schema_value(structured, &output_schema(name), "output").unwrap();
        let diagnostic = &structured["diagnostics"][0];
        assert_eq!(diagnostic["code"], INCOMPLETE_INDEX_CODE, "{result}");
        assert!(
            diagnostic["reason"].as_str().unwrap().contains("Bad.al"),
            "{result}"
        );
        let json = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(json).unwrap(),
            structured["result"]
        );
        let warning = result["content"][1]["text"].as_str().unwrap();
        assert!(
            warning.starts_with("Warning: ") && warning.contains("Bad.al"),
            "{warning}"
        );

        std::fs::write(dir.path().join("Bad.al"), "codeunit 50101 Bad { }").unwrap();
        let repaired = call(name, arguments).await;
        assert_eq!(repaired["content"].as_array().unwrap().len(), 1);
        assert!(
            repaired["structuredContent"].get("diagnostics").is_none(),
            "{repaired}"
        );
        std::fs::write(dir.path().join("Bad.al"), b"codeunit 50101 Bad { } // \xff").unwrap();
    }
}

/// `structured_content_matches_output_schema` checks hand-written payloads. This
/// checks what the dispatcher returns for a real call.
#[tokio::test(flavor = "multi_thread")]
async fn tools_call_getdiagnostics_matches_output_schema() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../al-test-harness/data/test_al_project");
    let workspace = ws();
    al_workspace::initialize_core_workspace(&workspace, &root)
        .await
        .expect("fixture project must initialize");

    let resp = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":32,"method":"tools/call",
            "params": {
                "name": "al_getdiagnostics",
                "arguments": {"file": root.join("src/HelloWorld.al").display().to_string()}
            }
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
    validate_schema_value(
        &resp["result"]["structuredContent"],
        &output_schema("al_getdiagnostics"),
        "structuredContent",
    )
    .expect("al_getdiagnostics output must match its advertised output schema");
}

#[tokio::test]
async fn tools_call_freeids_rejects_an_unknown_kind_at_the_schema() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":32,"method":"tools/call",
            "params": {"name": "al_freeids", "arguments": {"kind": "tabel"}}
        }),
    )
    .await
    .expect("response");
    let message = resp["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a misspelt kind must be refused: {resp}"));
    assert!(message.contains("arguments.kind"), "{message}");
    assert!(message.contains("tableextension"), "{message}");
}

#[tokio::test]
async fn agent_diagnostics_explain_all_four_actionable_environment_gaps() {
    let workspace = ws();
    let temp = tempfile::tempdir().expect("temp project");
    install_project(&workspace, temp.path(), Some("26.0.0.0")).await;

    let missing_symbols =
        agent_diagnostics(&workspace, "search", Some(&serde_json::json!([])), None).await;
    assert_eq!(missing_symbols[0]["code"], "AL_AGENT_MISSING_SYMBOLS");
    assert!(missing_symbols[0]["actions"]
        .as_array()
        .is_some_and(|actions| !actions.is_empty()));

    let missing_bc = agent_diagnostics(
        &workspace,
        "tests.run_auto",
        None,
        Some("No launch config found — create .vscode/launch.json or .zed/debug.json"),
    )
    .await;
    assert_eq!(missing_bc[0]["code"], "AL_AGENT_MISSING_BC_CONFIGURATION");

    let missing_bridge =
        agent_diagnostics(&workspace, "lint", Some(&serde_json::json!([])), None).await;
    assert!(missing_bridge
        .iter()
        .any(|diagnostic| diagnostic["code"] == "AL_AGENT_SEMANTIC_BRIDGE_UNAVAILABLE"));

    let unavailable_source = agent_diagnostics(
        &workspace,
        "source",
        Some(&serde_json::json!({"source_availability": "metadata_only"})),
        None,
    )
    .await;
    assert!(unavailable_source
        .iter()
        .any(|diagnostic| diagnostic["code"] == "AL_AGENT_PACKAGE_SOURCE_UNAVAILABLE"));
}

#[tokio::test]
async fn symbolsearch_surfaces_missing_symbol_recovery_in_structured_content() {
    let workspace = ws();
    let temp = tempfile::tempdir().expect("temp project");
    install_project(&workspace, temp.path(), Some("26.0.0.0")).await;
    let response = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 87,
            "method": "tools/call",
            "params": {
                "name": "al_symbolsearch",
                "arguments": {"query": "Customer"}
            }
        }),
    )
    .await
    .expect("response");
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(response["result"]["structuredContent"]["diagnostics"]
        .as_array()
        .is_some_and(|items| items
            .iter()
            .any(|item| item["code"] == "AL_AGENT_MISSING_SYMBOLS")));
}

#[tokio::test]
async fn al_runtests_reports_live_bc_tests_as_skipped_without_a_launch_config() {
    let workspace = ws();
    let temp = tempfile::tempdir().expect("temp project");
    install_project(&workspace, temp.path(), None).await;
    let path = temp.path().join("LiveOnly.Codeunit.al");
    let source = r#"codeunit 50100 "Live Only"
{
Subtype = Test;

[Test]
procedure CallsHttp()
var
    Client: HttpClient;
begin
end;
}
"#;
    workspace.file_index.add_file(path, source.to_string());

    let response = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 88,
            "method": "tools/call",
            "params": {"name": "al_runtests", "arguments": {}}
        }),
    )
    .await
    .expect("response");
    // A liveBc test no longer needs a launch config: it is reported as skipped.
    assert_eq!(response["result"]["isError"], false, "{response}");
    let structured = &response["result"]["structuredContent"];
    // No test ran, so the answer does not say success.
    assert_eq!(structured["success"], false, "{response}");
    assert_eq!(structured["noTestRan"], true, "{response}");
    assert_eq!(
        structured["noTestRanReason"],
        al_test::test_runner::LIVE_BC_SKIP_MESSAGE,
        "{response}"
    );
    assert_eq!(structured["result"]["totals"]["skipped"], 1, "{response}");
    assert_eq!(structured["result"]["totals"]["failed"], 0, "{response}");
    let routing = structured["result"]["routing"]
        .as_array()
        .expect("routing context");
    assert_eq!(routing.len(), 1, "{response}");
    assert_eq!(routing[0]["decision"], "liveBc");
    assert_eq!(routing[0]["runsLocally"], false);
    assert!(routing[0]["reasons"]
        .as_array()
        .is_some_and(|reasons| !reasons.is_empty()));
}

/// A build with errors and a red test run answer with a result, and the call
/// is marked as an error. The named tool and `al_call` answer alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_operation_is_an_error_for_the_named_tool_and_al_call() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P",
        "version":"1.0.0.0","platform":"26.0.0.0","application":"26.0.0.0","runtime":"15.0",
        "idRanges":[{"from":50100,"to":50199}]}"#;
    std::fs::write(dir.path().join("app.json"), manifest).unwrap();
    let tests = dir.path().join("Tests.Codeunit.al");
    let codeunit = |body: &str| format!("codeunit 50100 Tests {{ {body} }}");
    let passing = "Subtype = Test; [Test] procedure Good() begin end;";
    let failing = "[Test] procedure Bad() begin Error('expected one'); end;";

    let call = |name: &'static str, arguments: serde_json::Value| {
        let root = dir.path().to_path_buf();
        async move {
            let workspace = ws();
            al_workspace::initialize_core_workspace(&workspace, &root)
                .await
                .unwrap();
            let result = handle_mcp_message(
                &workspace,
                &Notify::new(),
                serde_json::json!({
                    "jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params": {"name": name, "arguments": arguments}
                }),
            )
            .await
            .expect("response")["result"]
                .clone();
            validate_schema_value(&result["structuredContent"], &output_schema(name), "output")
                .unwrap_or_else(|error| panic!("{error}: {result}"));
            let text = result["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(text).unwrap(),
                result["structuredContent"]["result"],
                "the first block is the result"
            );
            result
        }
    };
    let check = |result: &serde_json::Value, error: bool, success: bool, outcome: &str| {
        let structured = &result["structuredContent"];
        assert_eq!(result["isError"], error, "{result}");
        assert_eq!(structured["success"], success, "{result}");
        assert_eq!(structured["outcome"], outcome, "{result}");
        match structured["outcomeDetail"].as_str() {
            Some(detail) => assert_eq!(
                result["content"][1]["text"],
                format!("Outcome: {outcome}. {detail}")
            ),
            None => assert_eq!(outcome, "succeeded", "{result}"),
        }
    };

    for (name, arguments) in [
        ("al_runtests", serde_json::json!({})),
        ("al_call", serde_json::json!({"method": "tests.run_auto"})),
    ] {
        for (body, error, success, outcome) in [
            (format!("{passing} {failing}"), true, true, "failed"),
            (passing.to_string(), false, true, "succeeded"),
            (String::new(), false, false, "empty"),
        ] {
            std::fs::write(&tests, codeunit(&body)).unwrap();
            let result = call(name, arguments.clone()).await;
            check(&result, error, success, outcome);
            let no_test_ran = &result["structuredContent"]["noTestRan"];
            assert_eq!(no_test_ran.as_bool(), (!success).then_some(true));
        }
    }
    // Neither `alc` nor the native compiler builds an undeclared name.
    std::fs::write(
        &tests,
        codeunit("procedure Broken() begin Undeclared := 1; end;"),
    )
    .unwrap();
    for (name, arguments) in [
        ("al_build", serde_json::json!({})),
        ("al_call", serde_json::json!({"method": "compile"})),
    ] {
        let result = call(name, arguments).await;
        check(&result, true, true, "failed");
        let detail = result["structuredContent"]["outcomeDetail"].as_str();
        assert!(
            ["AL0118", "AL1022"]
                .iter()
                .any(|code| detail.unwrap().contains(code)),
            "{result}"
        );
    }
}

/// A call that could not index the project answers in the advertised shape.
#[test]
fn an_index_error_matches_the_output_schema() {
    for (params, method) in [
        (serde_json::json!({"name": "al_build"}), "compile"),
        (
            serde_json::json!({"name": "al_call", "arguments": {"method": "deps"}}),
            "deps",
        ),
    ] {
        let call = serde_json::json!({"id": 4, "method": "tools/call", "params": params});
        let response = call_not_run_result(&call, "no app.json");
        let structured = &response["result"]["structuredContent"];
        validate_schema_value(structured, &output_schema("al_build"), "output").unwrap();
        assert_eq!(response["id"], 4);
        assert_eq!(structured["method"], method);
        assert_eq!(structured["outcome"], "failed");
    }
}

#[tokio::test]
async fn tools_call_unknown_tool_is_an_error() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params": {"name": "al_frobnicate", "arguments": {}}
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["error"]["code"], -32602);
}

/// Methods do not need a hand-written MCP alias to be available. This
/// protects the architectural promise that MCP, CLI and Zed are entry
/// points to the same dispatcher rather than separate feature sets.
#[tokio::test]
async fn al_call_reaches_methods_without_named_aliases() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":5,"method":"tools/call",
            "params": {
                "name": "al_call",
                "arguments": {"method": "rules", "params": {}}
            }
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
}

#[tokio::test]
async fn al_call_requires_a_method() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params": {"name": "al_call", "arguments": {}}
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["error"]["code"], -32602, "resp: {resp}");
}

#[tokio::test]
async fn named_tools_reject_fractional_out_of_range_and_unknown_arguments() {
    for (name, arguments, expected) in [
        (
            "al_symbolsearch",
            serde_json::json!({"query": "Customer", "limit": 1.5}),
            "wrong JSON type",
        ),
        (
            "al_trace_event",
            serde_json::json!({"event": "OnPost", "depth": 0}),
            "at least 1",
        ),
        (
            "al_symbolsearch",
            serde_json::json!({"query": "Customer", "limt": 20}),
            "not a supported argument",
        ),
        (
            "al_debug",
            serde_json::json!({"cmd": "start", "breakOnError": "Sometimes"}),
            "supported shape",
        ),
        (
            "al_debug",
            serde_json::json!({"cmd": "start", "authentication": "UserPassword"}),
            "must be one of",
        ),
    ] {
        let resp = handle_mcp_message(
            &ws(),
            &Notify::new(),
            serde_json::json!({
                "jsonrpc":"2.0",
                "id":8,
                "method":"tools/call",
                "params":{"name":name, "arguments":arguments}
            }),
        )
        .await
        .expect("response");
        assert_eq!(resp["error"]["code"], -32602, "{resp}");
        assert!(
            resp["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(expected)),
            "{resp}"
        );
    }
}

/// `al_debug` must reach the stateful shared debug dispatcher rather than
/// merely appearing in `tools/list`. `stop` is intentionally safe without
/// a live BC connection and proves the whole MCP call path.
#[tokio::test]
async fn al_debug_reaches_the_shared_debug_dispatcher() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call",
            "params": {
                "name": "al_debug",
                "arguments": {"cmd": "stop"}
            }
        }),
    )
    .await
    .expect("response");
    assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
    let payload: serde_json::Value = serde_json::from_str(
        resp["result"]["content"][0]["text"]
            .as_str()
            .expect("text result"),
    )
    .expect("debug result JSON");
    assert_eq!(payload["cmd"], "stop");
    assert_eq!(payload["status"], "no active debug session");
}

/// `al_snapshot` is listed with its five actions, and the Production switch
/// and the token are in its schema.
#[tokio::test]
async fn al_snapshot_is_listed_with_its_actions() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await
    .expect("response");
    let list = resp["result"]["tools"].as_array().expect("tools array");
    let tool = list
        .iter()
        .find(|tool| tool["name"] == "al_snapshot")
        .expect("al_snapshot definition");
    let actions = tool["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");
    for action in ["start", "status", "finish", "list", "show"] {
        assert!(
            actions.iter().any(|value| value == action),
            "missing {action}"
        );
    }
    for property in [
        "config",
        "snaps",
        "breakOnNext",
        "allowProduction",
        "accessToken",
        "path",
    ] {
        assert!(
            tool["inputSchema"]["properties"].get(property).is_some(),
            "al_snapshot schema missing {property}"
        );
    }
    assert_eq!(
        tool["inputSchema"]["required"],
        serde_json::json!(["action"])
    );
    let description = tool["description"].as_str().expect("description");
    assert!(description.contains("snapshot debugging"), "{description}");
    assert!(description.contains("allowProduction"), "{description}");
}

/// The tools that connect to Business Central list the tenant declaration,
/// and `al_snapshot` validates a call that carries it.
#[tokio::test]
async fn connecting_tools_accept_the_declaration() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await
    .expect("response");
    let list = resp["result"]["tools"].as_array().expect("tools array");
    for name in ["al_debug", "al_snapshot"] {
        let tool = list
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} definition"));
        for property in ["cliTenant", "cliPurpose"] {
            assert!(
                tool["inputSchema"]["properties"][property].is_object(),
                "{name} schema missing {property}"
            );
        }
    }
    let snapshot = tools()
        .iter()
        .find(|tool| tool.name == "al_snapshot")
        .expect("al_snapshot ToolDef");
    assert_eq!(
        validate_tool_arguments(
            snapshot,
            &serde_json::json!({
                "action": "status",
                "cliTenant": "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d",
            }),
        ),
        Ok(())
    );
}

/// A call to `al_snapshot` reaches the daemon `snapshot` method: `action`
/// arrives as `cmd`. The store is an empty temp folder, so no BC call is made.
#[tokio::test]
async fn al_snapshot_routes_to_the_daemon_method() {
    let dir = tempfile::tempdir().unwrap();
    crate::server::daemon::use_test_store(dir.path().join("store"));
    let call = |arguments: serde_json::Value| {
        let workspace = ws();
        async move {
            handle_mcp_message(
                &workspace,
                &Notify::new(),
                serde_json::json!({
                    "jsonrpc":"2.0","id":9,"method":"tools/call",
                    "params": {"name": "al_snapshot", "arguments": arguments}
                }),
            )
            .await
            .expect("response")
        }
    };
    let listed = call(serde_json::json!({"action": "list"})).await;
    assert_eq!(listed["result"]["isError"], false, "resp: {listed}");
    let payload: serde_json::Value =
        serde_json::from_str(listed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["cmd"], "list");
    assert_eq!(payload["sessions"], serde_json::json!([]));

    let status = call(serde_json::json!({"action": "status"})).await;
    assert_eq!(status["result"]["isError"], true, "resp: {status}");
    let text = status["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("snapshot start"), "{text}");

    // The daemon checks the two wait parameters, so its answer shows that
    // they arrive.
    let alone = call(serde_json::json!({"action": "finish", "finishAfterSeconds": 5})).await;
    let text = alone["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("waitStartedSeconds"), "{text}");
    let waiting =
        serde_json::json!({"action": "finish", "waitStartedSeconds": 60, "finishAfterSeconds": 5});
    let text = call(waiting).await["result"]["content"][0]["text"].to_string();
    assert!(text.contains("no remembered snapshot session"), "{text}");

    let bad = call(serde_json::json!({"action": "download"})).await;
    assert_eq!(bad["error"]["code"], -32602, "resp: {bad}");
}

/// Every registered tool must advertise a well-formed JSON Schema and a
/// non-empty description, and every `required` field must actually be
/// declared in `properties` (otherwise an agent cannot satisfy it).
#[test]
fn every_tool_has_a_valid_schema_and_description() {
    for t in tools() {
        assert!(!t.name.trim().is_empty(), "tool name must be non-empty");
        assert!(
            t.name == "al_call" || !t.method.trim().is_empty(),
            "{}: method must be non-empty",
            t.name
        );
        assert!(
            !t.description.trim().is_empty(),
            "{}: description must be non-empty",
            t.name
        );

        let schema = (t.schema)();
        assert_eq!(
            schema["type"], "object",
            "{}: input schema must be an object",
            t.name
        );
        assert_eq!(
            schema["additionalProperties"], false,
            "{}: unknown top-level arguments must fail closed",
            t.name
        );
        let props = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{}: schema must declare `properties`", t.name));
        let required = schema["required"]
            .as_array()
            .unwrap_or_else(|| panic!("{}: schema must declare `required` (array)", t.name));
        for field in required {
            let field = field
                .as_str()
                .unwrap_or_else(|| panic!("{}: required entries must be strings", t.name));
            assert!(
                props.contains_key(field),
                "{}: required field `{field}` is not declared in properties",
                t.name
            );
        }

        let result = result_schema(t.name);
        if t.name == "al_call" {
            assert_eq!(
                result,
                serde_json::json!({}),
                "al_call must retain its heterogeneous generic result"
            );
        } else {
            assert!(
                result.get("type").is_some() || result.get("oneOf").is_some(),
                "{}: named tools need a materially useful result schema",
                t.name
            );
        }
    }
}

/// `object` and `byId` answer a workspace object without its members until the
/// daemon has built its call graph. A description that sends an agent there
/// for members has to say how to wait for them, or the first answer the agent
/// gets is `partial: true` with no `methods` or `fields`.
#[test]
fn a_description_that_sends_agents_to_by_id_names_wait_for_members() {
    for tool in tools() {
        if tool.description.contains("byId") {
            assert!(
                tool.description.contains("waitForMembers: true"),
                "{}: {}",
                tool.name,
                tool.description
            );
        }
    }
}

/// A named tool must accept exactly what the method behind it accepts.
/// `al_getdiagnostics` rejected `text` at its schema while `al_call` with
/// method `lint` took it, so an agent holding an unsaved buffer could lint
/// it only through the generic entry point. The catalog drives the check,
/// so a tool added over a document-reading method is covered on arrival.
#[test]
fn every_document_tool_accepts_the_document_arguments_its_method_takes() {
    for tool in tools() {
        let schema = tool_schema(tool);
        let properties = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{}: schema must declare `properties`", tool.name));
        if !crate::server::daemon::reads_document(tool.method) {
            assert!(
                !properties.contains_key("text"),
                "{}: `text` is only for a method that reads a document through the \
                 shared document parameters",
                tool.name
            );
            continue;
        }
        for argument in ["uri", "file", "text"] {
            assert!(
                properties.contains_key(argument),
                "{}: `{argument}` reaches method `{}`, so the schema must advertise it",
                tool.name,
                tool.method
            );
        }
        // `text` stands for a file the daemon may not open, and it needs
        // the path it stands for, so the pair has to pass validation.
        validate_tool_arguments(
            tool,
            &serde_json::json!({"file": "/outside/Unsaved.al", "text": "codeunit 1 X {}"}),
        )
        .unwrap_or_else(|error| {
            panic!(
                "{}: supplying unsaved text was rejected: {error}",
                tool.name
            )
        });
        // Either spelling of the path identifies the document on its own.
        validate_tool_arguments(tool, &serde_json::json!({"uri": "file:///tmp/X.al"}))
            .unwrap_or_else(|error| panic!("{}: `uri` was rejected: {error}", tool.name));
    }
}

fn tool_call(name: &str, arguments: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    })
}

/// The call every document method gets through `al_call`, and the error text it
/// answers with.
async fn document_call_error(
    workspace: &Arc<Workspace>,
    method: &str,
    params: serde_json::Value,
) -> String {
    let response = handle_mcp_message(
        workspace,
        &Notify::new(),
        tool_call(
            "al_call",
            serde_json::json!({"method": method, "params": params}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true, "{method}: {response}");
    response["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap_or_else(|| panic!("{method}: no error text in {response}"))
        .to_string()
}

#[tokio::test]
async fn every_document_method_names_the_locator_a_call_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = ws();
    install_project(&workspace, dir.path(), None).await;
    let (open, other) = (dir.path().join("Open.al"), dir.path().join("Other.al"));
    for path in [&open, &other] {
        std::fs::write(path, "codeunit 50100 X\n{\n}\n").unwrap();
    }
    let open_uri = url::Url::from_file_path(&open).unwrap();
    workspace
        .documents
        .open(open_uri.clone(), "codeunit 50100 X\n{\n}\n".to_string())
        .unwrap();

    for method in al_protocol::methods::TEXT_CAPABLE_METHODS {
        let error = document_call_error(&workspace, method, serde_json::json!({})).await;
        assert!(
            error.contains(method) && error.contains("'file'") && error.contains("'uri'"),
            "{method}: {error}"
        );
        assert_eq!(
            error.contains("'all': true"),
            matches!(*method, "lint" | "metrics"),
            "{method}: {error}"
        );
        for key in ["file", "uri"] {
            for blank in ["", "  "] {
                let error =
                    document_call_error(&workspace, method, serde_json::json!({key: blank})).await;
                assert!(
                    error.contains(&format!("'{key}' must not be empty")),
                    "{method}: {error}"
                );
            }
        }
        let error = document_call_error(&workspace, method, serde_json::json!({"text": "x"})).await;
        assert!(
            error.contains("'text' needs the 'uri' or 'file'"),
            "{method}: {error}"
        );
        // The document is open, which must not let one locator win silently.
        let error = document_call_error(
            &workspace,
            method,
            serde_json::json!({"uri": open_uri, "file": other}),
        )
        .await;
        assert!(error.contains("mutually exclusive"), "{method}: {error}");
    }
}

#[tokio::test]
async fn the_whole_project_default_of_lint_and_metrics_needs_no_locator() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = ws();
    install_project(&workspace, dir.path(), None).await;
    for method in ["lint", "metrics"] {
        for params in [
            serde_json::json!({"all": true}),
            serde_json::json!({"all": true, "file": "Absent.al"}),
        ] {
            let response = handle_mcp_message(
                &workspace,
                &Notify::new(),
                tool_call(
                    "al_call",
                    serde_json::json!({"method": method, "params": params}),
                ),
            )
            .await
            .unwrap();
            assert_eq!(response["result"]["isError"], false, "{method}: {response}");
        }
    }
}

/// What the generated schema lets through without a locator, the handler
/// refuses by name, and the listed description says so before the call.
#[tokio::test]
async fn every_document_tool_describes_and_reports_a_missing_locator() {
    let workspace = ws();
    let listed = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await
    .unwrap();
    let mut checked = 0;
    for tool in tools()
        .iter()
        .filter(|tool| crate::server::daemon::reads_document(tool.method))
    {
        checked += 1;
        let entry = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == tool.name)
            .unwrap();
        let description = entry["description"].as_str().unwrap();
        assert!(
            description.contains("Needs 'file' or 'uri'"),
            "{}: {description}",
            tool.name
        );
        // Some clients refuse a tool whose input schema has a combinator at
        // the top level.
        for combinator in ["anyOf", "oneOf", "allOf", "not"] {
            assert!(
                entry["inputSchema"].get(combinator).is_none(),
                "{}",
                tool.name
            );
        }
        for (arguments, expected) in [
            (serde_json::json!({}), "needs the document"),
            (serde_json::json!({"file": ""}), "'file' must not be empty"),
            (serde_json::json!({"uri": " "}), "'uri' must not be empty"),
            (serde_json::json!({"text": "x"}), "'text' needs"),
            (
                serde_json::json!({"file": "/p/X.al", "uri": "file:///p/X.al"}),
                "mutually exclusive",
            ),
        ] {
            validate_schema_value(&arguments, &entry["inputSchema"], "arguments").unwrap();
            let response =
                handle_mcp_message(&workspace, &Notify::new(), tool_call(tool.name, arguments))
                    .await
                    .unwrap();
            assert_eq!(response["result"]["isError"], true, "{response}");
            let error = response["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap();
            assert!(error.contains(expected), "{}: {error}", tool.name);
        }
    }
    assert!(checked > 0, "no named tool reads a document");
}

#[test]
fn mcp_reference_lists_exactly_the_named_tool_registry() {
    let registered = tools()
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<std::collections::BTreeSet<_>>();
    let reference = include_str!("../../../../../Docs/reference/mcp-tools.md");
    let documented = reference
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|line| line.split_once('`').map(|(tool, _)| tool))
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        documented, registered,
        "Docs/reference/mcp-tools.md must list exactly every named MCP tool"
    );
}

/// The agent surface (suggest-event, test-classify,
/// test-coverage, live test snapshots, dependency-graph) is registered and listed.
#[tokio::test]
async fn tools_list_includes_the_broadened_agent_surface() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/list"}),
    )
    .await
    .expect("response");
    let list = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = list.iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "al_suggestevent",
        "al_testclassify",
        "al_testcoverage",
        "al_testsnapshot",
        "al_testsnapshotreplay",
        "al_depgraph",
        "al_freeids",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
}

#[test]
fn min_items_is_enforced_for_array_arguments() {
    let tool = tools()
        .iter()
        .find(|tool| tool.name == "al_testsnapshot")
        .expect("al_testsnapshot is registered");
    let error = validate_tool_arguments(
        tool,
        &serde_json::json!({
            "codeunitId": 50100,
            "codeunitName": "Tests",
            "methodName": "Run",
            "bcVersion": "26.0",
            "outputPath": "snapshots/base.json",
            "breakpoints": [],
        }),
    )
    .expect_err("an empty breakpoints array violates the published minItems: 1");
    assert!(
        error.contains("at least 1 item"),
        "unexpected message: {error}"
    );

    validate_tool_arguments(
        tool,
        &serde_json::json!({
            "codeunitId": 50100,
            "codeunitName": "Tests",
            "methodName": "Run",
            "bcVersion": "26.0",
            "outputPath": "snapshots/base.json",
            "breakpoints": [{"file": "T.al", "line": 12}],
        }),
    )
    .expect("one breakpoint satisfies the schema");
}

/// `handle_mcp_message` treated `"id": null` as a notification while the
/// session layer treated it as a request, so such a call silently hung.
#[tokio::test]
async fn a_null_id_is_answered_on_both_paths() {
    let response = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","id":null,"method":"ping"}),
    )
    .await
    .expect("a request with a null id must receive a response");
    assert!(response["id"].is_null());
    assert_eq!(response["result"], serde_json::json!({}));
}

#[test]
fn only_tools_call_requests_are_dispatched_concurrently() {
    assert!(is_long_running_call(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "al_build", "arguments": {}}
    })));
    // Lifecycle traffic stays on the reader loop so ordering is preserved.
    assert!(!is_long_running_call(
        &serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})
    ));
    // A notification has no response to write.
    assert!(!is_long_running_call(
        &serde_json::json!({"jsonrpc": "2.0", "method": "tools/call"})
    ));
    // A malformed envelope is rejected by the session layer, not spawned.
    assert!(!is_long_running_call(
        &serde_json::json!({"id": 3, "method": "tools/call"})
    ));
}

#[test]
fn cancellation_keys_distinguish_string_and_numeric_ids() {
    assert_eq!(
        cancellation_key(&serde_json::json!(7)),
        cancellation_key(&serde_json::json!(7))
    );
    assert_ne!(
        cancellation_key(&serde_json::json!(7)),
        cancellation_key(&serde_json::json!("7"))
    );
}

#[tokio::test]
async fn a_running_call_id_is_refused() {
    let mut in_flight = HashMap::new();
    in_flight.insert(
        "7".to_string(),
        InFlightCall {
            task: tokio::spawn(std::future::pending::<()>()),
            request_bytes: 1,
        },
    );

    let refusal = duplicate_call_error(&in_flight, "7", &serde_json::json!(7))
        .expect("a second call with a running id must be refused");
    assert_eq!(refusal["error"]["code"], -32600);
    assert_eq!(refusal["id"], 7);
    assert_eq!(
        refusal["error"]["message"],
        "request id 7 is already in use by a running call"
    );
    assert!(duplicate_call_error(&in_flight, "8", &serde_json::json!(8)).is_none());

    if let Some(call) = in_flight.remove("7") {
        call.task.abort();
    }
}

#[tokio::test]
async fn notifications_get_no_response() {
    let resp = handle_mcp_message(
        &ws(),
        &Notify::new(),
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    assert!(resp.is_none());
}

fn initialize_message(id: u64) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "test-client", "version": "1.0.0"}
        }
    })
}

#[tokio::test]
async fn session_enforces_initialize_then_initialized_notification() {
    let ws = ws();
    let shutdown = Notify::new();
    let mut lifecycle = McpLifecycle::default();

    let before = handle_mcp_session_message(
        &ws,
        &shutdown,
        &mut lifecycle,
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await
    .expect("pre-initialize request must receive an error");
    assert_eq!(before["error"]["code"], -32002);

    let initialized =
        handle_mcp_session_message(&ws, &shutdown, &mut lifecycle, initialize_message(2))
            .await
            .expect("initialize response");
    assert!(initialized["result"].is_object());
    assert_eq!(lifecycle, McpLifecycle::AwaitingInitializedNotification);

    let too_early = handle_mcp_session_message(
        &ws,
        &shutdown,
        &mut lifecycle,
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
    )
    .await
    .expect("request before initialized notification must error");
    assert_eq!(too_early["error"]["code"], -32002);

    assert!(handle_mcp_session_message(
        &ws,
        &shutdown,
        &mut lifecycle,
        serde_json::json!({
            "jsonrpc":"2.0",
            "method":"notifications/initialized"
        }),
    )
    .await
    .is_none());
    assert_eq!(lifecycle, McpLifecycle::Ready);

    let list = handle_mcp_session_message(
        &ws,
        &shutdown,
        &mut lifecycle,
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
    )
    .await
    .expect("ready request");
    assert!(list["result"]["tools"].is_array());
}

#[tokio::test]
async fn session_rejects_incomplete_or_duplicate_initialization() {
    let ws = ws();
    let shutdown = Notify::new();
    let mut lifecycle = McpLifecycle::default();
    let incomplete = handle_mcp_session_message(
        &ws,
        &shutdown,
        &mut lifecycle,
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"initialize",
            "params":{"protocolVersion": MCP_PROTOCOL_VERSION}
        }),
    )
    .await
    .expect("invalid params response");
    assert_eq!(incomplete["error"]["code"], -32602);
    assert_eq!(lifecycle, McpLifecycle::Uninitialized);

    handle_mcp_session_message(&ws, &shutdown, &mut lifecycle, initialize_message(2))
        .await
        .expect("first initialize");
    let duplicate =
        handle_mcp_session_message(&ws, &shutdown, &mut lifecycle, initialize_message(3))
            .await
            .expect("duplicate response");
    assert_eq!(duplicate["error"]["code"], -32600);
}

#[tokio::test]
async fn session_rejects_malformed_json_rpc_envelopes() {
    for message in [
        serde_json::json!([]),
        serde_json::json!({"jsonrpc":"1.0","id":1,"method":"initialize"}),
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":42}),
    ] {
        let response = handle_mcp_session_message(
            &ws(),
            &Notify::new(),
            &mut McpLifecycle::default(),
            message,
        )
        .await
        .expect("invalid request response");
        assert_eq!(response["error"]["code"], -32600, "{response}");
    }
}

/// A daemon error can quote a name or path read from the repository. The text
/// an MCP client decodes must carry each control character as its escape, so a
/// terminal that shows the error does not act on it. A successful result is
/// already escaped by serde.
#[tokio::test]
async fn a_tool_error_carries_repository_controls_as_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let workspace = ws();
    install_project(&workspace, &root, None).await;
    let header = serde_json::json!({
        "run_id": "r", "codeunit_id": 50100, "method_name": "M",
        "bc_version": "26.0", "source_hash": "00", "captured_at": 1, "samples": []
    });
    let sample = serde_json::json!({
        "breakpoint_id": 1, "file": "src/\u{1b}]0;pwned\u{7}\u{1b}[2J.al", "line": 1,
        "iteration": 0, "variables": {}
    });
    std::fs::write(
        root.join("shipped.snap.json"),
        format!("{header}\n{sample}\n"),
    )
    .unwrap();

    let resp = handle_mcp_message(
        &workspace,
        &Notify::new(),
        serde_json::json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call",
            "params": {"name": "al_call", "arguments": {
                "method": "tests.snapshot_validate",
                "params": {"snapshotPath": root.join("shipped.snap.json").to_str().unwrap()}
            }}
        }),
    )
    .await
    .expect("response");

    let result = &resp["result"];
    assert_eq!(result["isError"], true, "{resp}");
    let text = result["content"][0]["text"].as_str().unwrap();
    let structured = result["structuredContent"]["error"].as_str().unwrap();
    for shown in [text, structured] {
        assert!(
            !shown.chars().any(|ch| ch.is_control() && ch != '\n'),
            "control character in {shown:?}"
        );
        assert!(
            shown.contains(r"src/\u{1b}]0;pwned\u{7}\u{1b}[2J.al"),
            "the escaped path is missing from {shown:?}"
        );
    }
    assert_eq!(text, structured);
}

#[test]
fn session_id_minus_one_passes_schema_validation() {
    let tool = tools()
        .iter()
        .find(|tool| tool.name == "al_snapshot")
        .expect("ToolDef");
    let args = |session: i64| serde_json::json!({ "action": "start", "sessionId": session });
    assert_eq!(validate_tool_arguments(tool, &args(-1)), Ok(()));
    assert!(validate_tool_arguments(tool, &args(-2)).is_err());
}

/// Every tool that reaches Business Central takes the tenant
/// guard parameters.
#[test]
fn every_business_central_tool_accepts_cli_tenant_and_purpose() {
    let mut checked = 0;
    for tool in tools().iter().filter(|tool| tool.name != "al_call") {
        if !connects_to_bc(tool.method) {
            continue;
        }
        let schema = tool_schema(tool);
        for property in ["cliTenant", "cliPurpose"] {
            assert!(
                schema["properties"][property].is_object(),
                "{} schema missing {property}",
                tool.name
            );
        }
        checked += 1;
    }
    assert!(
        checked >= 6,
        "only {checked} tools connect to Business Central"
    );
    let debug = tools()
        .iter()
        .find(|tool| tool.name == "al_debug")
        .expect("al_debug ToolDef");
    assert_eq!(
        validate_tool_arguments(
            debug,
            &serde_json::json!({
                "cmd": "start",
                "cliTenant": "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d",
            }),
        ),
        Ok(())
    );
}

/// The structured content of `al_getdiagnostics` and of both
/// `al_build` backends matches the advertised output schema.
#[test]
fn structured_content_matches_output_schema() {
    let diagnostics = serde_json::json!({
        "success": true,
        "outcome": "succeeded",
        "tool": "al_getdiagnostics",
        "method": "lint",
        "result": [{"message": "Field has no DataClassification", "line": 3}],
    });
    validate_schema_value(
        &diagnostics,
        &output_schema("al_getdiagnostics"),
        "structuredContent",
    )
    .expect("lint array matches the schema");

    for verification_level in [
        serde_json::Value::Null,
        serde_json::json!("native-syntax-project-binding-symbol-graph"),
    ] {
        let build = serde_json::json!({
            "success": true,
            "outcome": "succeeded",
            "tool": "al_build",
            "method": "compile",
            "result": {
                "success": true,
                "diagnostics": [],
                "appPath": null,
                "output": "",
                "backend": "alc",
                "validated": true,
                "verificationLevel": verification_level,
            },
        });
        validate_schema_value(&build, &output_schema("al_build"), "structuredContent")
            .expect("build result matches the schema");
    }
}

/// `al_symbolsearch` states the limit MCP applies and keeps its
/// maximum.
#[test]
fn symbol_search_limit_says_default_50_and_keeps_its_maximum() {
    let tool = tools()
        .iter()
        .find(|tool| tool.name == "al_symbolsearch")
        .expect("al_symbolsearch ToolDef");
    let schema = tool_schema(tool);
    assert_eq!(schema["properties"]["limit"]["maximum"], 500_000);
    assert!(!tool.description.contains("default 20"));
}

/// With background analysis off, a diagnostic note for `hover`
/// does not start the semantic bridge.
#[tokio::test]
async fn agent_diagnostics_do_not_start_the_bridge_without_background_analysis() {
    let workspace = ws();
    {
        let mut config = workspace.config.write().await;
        config.enable_code_analysis = true;
        config.background_code_analysis = false;
    }

    let notes = agent_diagnostics(&workspace, "hover", None, None).await;

    assert!(workspace.semantic.read().await.is_none());
    assert!(notes.iter().any(
        |note| note["code"] == "AL_AGENT_SEMANTIC_BRIDGE_UNAVAILABLE"
            && note["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("backgroundCodeAnalysis"))
    ));
}

/// One `serve_mcp` run over in-memory pipes. The test writes requests to
/// `input` and reads responses from `output`.
struct McpPipe {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn start_server(workspace: Arc<Workspace>, call_permits: Arc<tokio::sync::Semaphore>) -> McpPipe {
    start_server_with(workspace, call_permits, McpIndex::ready())
}

fn start_server_with(
    workspace: Arc<Workspace>,
    call_permits: Arc<tokio::sync::Semaphore>,
    index: McpIndex,
) -> McpPipe {
    start_limited_server(
        workspace,
        call_permits,
        index,
        1 << 20,
        SessionLimits::default(),
    )
}

/// `unread` is how many bytes of output the client's pipe takes before the
/// server's writes wait.
fn start_limited_server(
    workspace: Arc<Workspace>,
    call_permits: Arc<tokio::sync::Semaphore>,
    index: McpIndex,
    unread: usize,
    limits: SessionLimits,
) -> McpPipe {
    let (input, server_input) = tokio::io::duplex(1 << 20);
    let (server_output, output) = tokio::io::duplex(unread);
    let server = tokio::spawn(serve_mcp(
        workspace,
        Arc::new(Notify::new()),
        BufReader::new(server_input),
        server_output,
        call_permits,
        Arc::new(index),
        limits,
    ));
    McpPipe {
        input,
        output: BufReader::new(output),
        server,
    }
}

fn permits(count: usize) -> Arc<tokio::sync::Semaphore> {
    Arc::new(tokio::sync::Semaphore::new(count))
}

async fn send(input: &mut DuplexStream, message: serde_json::Value) {
    input
        .write_all(format!("{message}\n").as_bytes())
        .await
        .expect("write a request");
}

/// The next response frame, or `None` once the output is closed. A frame that
/// does not arrive within 30 seconds fails the test.
async fn next_frame(output: &mut BufReader<DuplexStream>) -> Option<serde_json::Value> {
    let mut line = String::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        output.read_line(&mut line),
    )
    .await
    .expect("no response frame within 30 seconds");
    if read.expect("read a response frame") == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim()).expect("response frame is JSON"))
}

async fn drain(output: &mut BufReader<DuplexStream>) -> Vec<serde_json::Value> {
    let mut frames = Vec::new();
    while let Some(frame) = next_frame(output).await {
        frames.push(frame);
    }
    frames
}

/// Ends the run and returns every frame still unread. The caller drops any
/// guard first, so blocked calls can answer. EOF on the input stops the loop,
/// and the output closes once every call task has finished.
async fn finish(pipe: McpPipe) -> Vec<serde_json::Value> {
    let McpPipe {
        input,
        mut output,
        server,
    } = pipe;
    drop(input);
    let frames = drain(&mut output).await;
    server
        .await
        .expect("serve task joins")
        .expect("serve_mcp returns Ok at EOF");
    frames
}

async fn handshake(pipe: &mut McpPipe) {
    send(&mut pipe.input, initialize_message(1)).await;
    let response = next_frame(&mut pipe.output)
        .await
        .expect("initialize answer");
    assert_eq!(response["id"], 1);
    send(
        &mut pipe.input,
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
}

/// A `status` call. It waits in `refresh_trust` while the test holds the
/// `project` write lock.
fn status_call(id: u64) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "al_call", "arguments": {"method": "status"}}
    })
}

fn ping(id: u64) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"})
}

fn cancelled(request_id: u64) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": request_id}
    })
}

#[tokio::test]
async fn a_repeated_running_id_is_refused_in_the_loop() {
    let workspace = ws();
    let guard = workspace.project.write().await;
    let mut pipe = start_server(Arc::clone(&workspace), permits(MAX_MCP_CALLS_IN_FLIGHT));
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(7)).await;
    send(&mut pipe.input, status_call(7)).await;
    send(&mut pipe.input, ping(99)).await;

    let mut before_ping = Vec::new();
    loop {
        let frame = next_frame(&mut pipe.output)
            .await
            .expect("ping answer before EOF");
        if frame["id"] == 99 {
            break;
        }
        before_ping.push(frame);
    }
    assert!(
        before_ping
            .iter()
            .any(|frame| frame["id"] == 7 && frame["error"]["code"] == -32600),
        "the repeated call 7 is refused before the ping answer, got {before_ping:?}"
    );

    drop(guard);
    finish(pipe).await;
}

#[tokio::test]
async fn ping_is_answered_while_eight_calls_wait() {
    let workspace = ws();
    let guard = workspace.project.write().await;
    let mut pipe = start_server(Arc::clone(&workspace), permits(MAX_MCP_CALLS_IN_FLIGHT));
    handshake(&mut pipe).await;
    for id in 1..=MAX_MCP_CALLS_IN_FLIGHT as u64 {
        send(&mut pipe.input, status_call(id)).await;
    }
    send(&mut pipe.input, ping(99)).await;

    let first = next_frame(&mut pipe.output)
        .await
        .expect("a frame before EOF");
    assert_eq!(first["id"], 99);

    drop(guard);
    finish(pipe).await;
}

#[tokio::test]
async fn a_call_cancelled_while_it_waits_never_answers() {
    let workspace = ws();
    let guard = workspace.project.write().await;
    let call_permits = permits(1);
    let mut pipe = start_server(Arc::clone(&workspace), Arc::clone(&call_permits));
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(1)).await;
    // Call 2 must be the one that waits, so wait until call 1 holds the permit.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while call_permits.available_permits() != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "call 1 never took the only permit"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    send(&mut pipe.input, status_call(2)).await;
    send(&mut pipe.input, cancelled(2)).await;
    // The reader handles messages in order. This answer shows the cancel was
    // processed while call 1 still holds the only permit.
    send(&mut pipe.input, ping(99)).await;
    let answer = next_frame(&mut pipe.output)
        .await
        .expect("ping answer before EOF");
    assert_eq!(answer["id"], 99);

    drop(guard);
    let frames = finish(pipe).await;
    assert!(
        frames.iter().any(|frame| frame["id"] == 1),
        "call 1 answers, got {frames:?}"
    );
    assert!(
        frames.iter().all(|frame| frame["id"] != 2),
        "cancelled call 2 answered: {frames:?}"
    );
}

#[tokio::test]
async fn a_call_without_a_permit_does_not_start() {
    let workspace = ws();
    let call_permits = permits(1);
    let held = Arc::clone(&call_permits)
        .acquire_owned()
        .await
        .expect("take the only permit");
    let mut pipe = start_server(Arc::clone(&workspace), Arc::clone(&call_permits));
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(5)).await;

    drop(pipe.input);
    pipe.server
        .await
        .expect("serve task joins")
        .expect("serve_mcp returns Ok at EOF");
    // Closing the semaphore wakes the waiting call, which returns without answering.
    call_permits.close();
    drop(held);
    let frames = drain(&mut pipe.output).await;
    assert!(
        frames.iter().all(|frame| frame["id"] != 5),
        "call 5 answered without a permit: {frames:?}"
    );
}

/// An index that counts the calls that start and answers each with an error.
/// A failed build is not kept, so every started call asks for one. The build
/// waits for a permit of `release`.
fn counting_index(
    started: &Arc<std::sync::atomic::AtomicUsize>,
    release: &Arc<tokio::sync::Semaphore>,
) -> McpIndex {
    let (started, release) = (Arc::clone(started), Arc::clone(release));
    McpIndex::new(move || {
        let (started, release) = (Arc::clone(&started), Arc::clone(&release));
        Box::pin(async move {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            release.acquire().await.unwrap().forget();
            Err("no index in this test".to_string())
        })
    })
}

async fn wait_until(what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !reached() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn ended(server: tokio::task::JoinHandle<std::io::Result<()>>) -> std::io::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), server)
        .await
        .expect("the server did not end within 30 seconds")
        .expect("serve task joins")
}

/// The client closes its reading end and keeps the input open.
#[tokio::test]
async fn a_closed_reader_ends_the_server_and_starts_no_waiting_call() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut pipe = start_server_with(ws(), permits(1), counting_index(&started, &release));
    handshake(&mut pipe).await;
    for id in 2..6 {
        send(&mut pipe.input, status_call(id)).await;
    }
    send(&mut pipe.input, ping(99)).await;
    answer_to(&mut pipe.output, 99).await;
    let McpPipe {
        input,
        output,
        server,
    } = pipe;
    drop(output);
    release.add_permits(10);

    let error = ended(server).await.expect_err("the output is closed");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        started.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a waiting call started after the write failed"
    );
    drop(input);
}

/// A failed `ping` answer stops the calls that run, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_reply_cancels_the_running_calls() {
    let workspace = ws();
    let call_permits = permits(1);
    let pause = crate::server::cancel::test_pause::pause_work_of(&call_permits);
    let mut pipe = start_server(Arc::clone(&workspace), Arc::clone(&call_permits));
    handshake(&mut pipe).await;
    send(&mut pipe.input, object_call(2)).await;
    wait_until("call 2 never ran", || pause.arrived() == 1).await;
    let McpPipe {
        mut input,
        output,
        server,
    } = pipe;
    drop(output);
    send(&mut input, ping(99)).await;
    wait_until("the write failure was not signalled", || {
        call_permits.is_closed()
    })
    .await;
    assert!(
        !server.is_finished(),
        "the server left while blocking work still ran"
    );
    drop(pause);
    ended(server).await.expect_err("the output is closed");
    assert_eq!(call_permits.available_permits(), 1);
}

/// The client reads nothing for a while. Its unread answers hold their slots,
/// no further call starts, and a cancel of a waiting call still works.
#[tokio::test]
async fn a_slow_reader_holds_the_slots_and_loses_no_answer() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(100));
    let call_permits = permits(2);
    let mut pipe = start_limited_server(
        ws(),
        Arc::clone(&call_permits),
        counting_index(&started, &release),
        64,
        SessionLimits::default(),
    );
    handshake(&mut pipe).await;
    for id in 2..7 {
        send(&mut pipe.input, status_call(id)).await;
    }
    send(&mut pipe.input, cancelled(5)).await;
    send(&mut pipe.input, ping(99)).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // The first two calls can share one build.
    assert!(
        started.load(std::sync::atomic::Ordering::SeqCst) <= 2,
        "a call started while two answers were unread"
    );
    assert_eq!(call_permits.available_permits(), 0);

    let mut ids = Vec::new();
    while ids.len() < 5 {
        let frame = next_frame(&mut pipe.output).await.expect("an answer");
        ids.push(frame["id"].as_u64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, [2, 3, 4, 6, 99]);
    assert!(finish(pipe).await.is_empty());
}

/// Call 2 is cancelled while its frame is half written, call 3 while it waits
/// for room in the queue. The first frame arrives whole, the second never.
#[tokio::test]
async fn a_cancel_while_writing_leaves_whole_frames() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let call_permits = permits(2);
    let mut pipe = start_limited_server(
        ws(),
        Arc::clone(&call_permits),
        counting_index(&started, &release),
        64,
        SessionLimits {
            answer_bytes: 1,
            ..SessionLimits::default()
        },
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(2)).await;
    release.add_permits(1);
    // One byte of the answer shows that its write has begun.
    let first = pipe.output.fill_buf().await.unwrap().to_vec();
    assert!(!first.is_empty() && !first.contains(&b'\n'));
    send(&mut pipe.input, cancelled(2)).await;

    send(&mut pipe.input, status_call(3)).await;
    release.add_permits(1);
    wait_until("call 3 never ended its work", || {
        started.load(std::sync::atomic::Ordering::SeqCst) == 2 && release.available_permits() == 0
    })
    .await;
    assert_eq!(call_permits.available_permits(), 0);
    send(&mut pipe.input, cancelled(3)).await;
    wait_until("the cancelled call 3 kept its slot", || {
        call_permits.available_permits() == 1
    })
    .await;

    send(&mut pipe.input, ping(99)).await;
    let frames = [
        next_frame(&mut pipe.output).await.unwrap(),
        next_frame(&mut pipe.output).await.unwrap(),
    ];
    assert_eq!(frames[0]["id"], 2);
    assert_eq!(frames[1]["id"], 99);
    assert!(finish(pipe).await.is_empty());
}

/// An ID is in use while its call runs or waits, and free once it answered or
/// was cancelled.
#[tokio::test]
async fn an_id_is_refused_while_its_call_waits_and_free_afterwards() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut pipe = start_server_with(ws(), permits(1), counting_index(&started, &release));
    handshake(&mut pipe).await;
    for id in [2, 3, 3] {
        send(&mut pipe.input, status_call(id)).await;
    }
    let refused = next_frame(&mut pipe.output).await.unwrap();
    assert_eq!(
        (&refused["id"], &refused["error"]["code"]),
        (&3.into(), &(-32600).into())
    );

    send(&mut pipe.input, cancelled(3)).await;
    send(&mut pipe.input, status_call(3)).await;
    release.add_permits(10);
    for id in [2, 3] {
        let answer = next_frame(&mut pipe.output).await.unwrap();
        assert_eq!(answer["id"], id);
        assert!(answer["result"].is_object(), "{answer}");
    }
    send(&mut pipe.input, status_call(2)).await;
    assert_eq!(next_frame(&mut pipe.output).await.unwrap()["id"], 2);
    assert!(finish(pipe).await.is_empty());
}

#[tokio::test]
async fn a_call_over_the_admission_limits_is_refused_at_once() {
    let line = status_call(2).to_string().len() + 1;
    for (limits, expected) in [
        (
            SessionLimits {
                calls: 2,
                ..SessionLimits::default()
            },
            "2 tool calls",
        ),
        (
            SessionLimits {
                request_bytes: line * 2,
                ..SessionLimits::default()
            },
            "bytes of tool calls",
        ),
    ] {
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut pipe = start_limited_server(
            ws(),
            permits(1),
            counting_index(&started, &release),
            1 << 20,
            limits,
        );
        handshake(&mut pipe).await;
        for id in [2, 3, 4] {
            send(&mut pipe.input, status_call(id)).await;
        }
        let refused = next_frame(&mut pipe.output).await.unwrap();
        assert_eq!(refused["id"], 4);
        assert_eq!(refused["result"]["isError"], true);
        let content = &refused["result"]["structuredContent"];
        assert_eq!(content["outcome"], "failed");
        assert!(
            content["error"].as_str().unwrap().contains(expected),
            "{refused}"
        );
        // Both admitted calls answer, and the refused one can be sent again.
        release.add_permits(10);
        for id in [2, 3] {
            assert_eq!(next_frame(&mut pipe.output).await.unwrap()["id"], id);
        }
        send(&mut pipe.input, status_call(4)).await;
        let answer = next_frame(&mut pipe.output).await.unwrap();
        assert_eq!(answer["id"], 4);
        assert!(!answer.to_string().contains("busy"), "{answer}");
        finish(pipe).await;
    }
}

/// EOF lets the running call answer and starts no waiting one.
#[tokio::test]
async fn a_clean_shutdown_answers_the_running_call() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut pipe = start_server_with(ws(), permits(1), counting_index(&started, &release));
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(2)).await;
    send(&mut pipe.input, status_call(3)).await;
    send(&mut pipe.input, ping(99)).await;
    answer_to(&mut pipe.output, 99).await;
    let McpPipe {
        input,
        mut output,
        server,
    } = pipe;
    drop(input);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    release.add_permits(10);
    let frames = drain(&mut output).await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["id"], 2);
    ended(server).await.expect("EOF is a clean end");
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_shutdown_does_not_wait_for_a_call_that_does_not_end() {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut pipe = start_limited_server(
        ws(),
        permits(1),
        counting_index(&started, &release),
        1 << 20,
        SessionLimits {
            grace: std::time::Duration::from_millis(50),
            ..SessionLimits::default()
        },
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(2)).await;
    assert!(finish(pipe).await.is_empty());
}

fn tools_list(id: u64) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"})
}

/// The next frame that answers `id`, skipping any other.
async fn answer_to(output: &mut BufReader<DuplexStream>, id: u64) -> serde_json::Value {
    loop {
        let frame = next_frame(output).await.expect("an answer before EOF");
        if frame["id"] == id {
            return frame;
        }
    }
}

/// An index whose build counts its runs and waits for `release` before it
/// ends, so two first calls overlap.
fn counted_index(builds: &Arc<std::sync::atomic::AtomicUsize>, release: &Arc<Notify>) -> McpIndex {
    let builds = Arc::clone(builds);
    let release = Arc::clone(release);
    McpIndex::new(move || {
        let builds = Arc::clone(&builds);
        let release = Arc::clone(&release);
        Box::pin(async move {
            builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            release.notified().await;
            Ok(())
        })
    })
}

#[tokio::test]
async fn initialize_and_tools_list_build_no_index() {
    let workspace = ws();
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let mut pipe = start_server_with(
        Arc::clone(&workspace),
        permits(MAX_MCP_CALLS_IN_FLIGHT),
        counted_index(&builds, &release),
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, tools_list(2)).await;
    let listed = answer_to(&mut pipe.output, 2).await;
    assert!(
        listed["result"]["tools"].is_array(),
        "tools/list answers: {listed}"
    );
    send(&mut pipe.input, ping(3)).await;
    answer_to(&mut pipe.output, 3).await;
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 0);

    send(&mut pipe.input, status_call(4)).await;
    release.notify_one();
    answer_to(&mut pipe.output, 4).await;
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
    finish(pipe).await;
}

#[tokio::test]
async fn two_first_calls_build_the_index_once() {
    let workspace = ws();
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let mut pipe = start_server_with(
        Arc::clone(&workspace),
        permits(MAX_MCP_CALLS_IN_FLIGHT),
        counted_index(&builds, &release),
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(1)).await;
    send(&mut pipe.input, status_call(2)).await;
    // The reader handles messages in order, so both calls have been spawned
    // once the ping is answered. The build is still waiting for `release`.
    send(&mut pipe.input, ping(99)).await;
    answer_to(&mut pipe.output, 99).await;
    release.notify_one();
    let frames = finish(pipe).await;
    for id in [1, 2] {
        assert!(
            frames.iter().any(|frame| frame["id"] == id),
            "call {id} answers, got {frames:?}"
        );
    }
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Callers that wait for a build share its failure. The next call starts one
/// new build, and a success is kept.
#[tokio::test]
async fn a_failed_build_is_shared_and_then_tried_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let builds = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let index = Arc::new(McpIndex::new({
        let (builds, release) = (Arc::clone(&builds), Arc::clone(&release));
        move || {
            let run = builds.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.acquire().await.unwrap().forget();
                match run {
                    0 => Err("broken manifest".to_string()),
                    1 => panic!("the build task stops"),
                    _ => Ok(()),
                }
            })
        }
    }));
    let call = || {
        let index = Arc::clone(&index);
        tokio::spawn(async move { index.ensure().await })
    };
    let callers = |count: usize| (0..count).map(|_| call()).collect::<Vec<_>>();

    for (run, expected) in [
        (1, Some("broken manifest")),
        (2, Some("stopped before it finished")),
        (3, None),
    ] {
        let waiting = callers(5);
        // One caller gives up. The build goes on for the others.
        let cancelled = call();
        tokio::task::yield_now().await;
        cancelled.abort();
        release.add_permits(1);
        for caller in waiting {
            let outcome = caller.await.unwrap();
            match expected {
                Some(text) => assert!(
                    outcome.as_ref().is_err_and(|error| error.contains(text)),
                    "{outcome:?}"
                ),
                None => assert_eq!(outcome, Ok(())),
            }
        }
        assert_eq!(builds.load(Ordering::SeqCst), run);
    }
    assert_eq!(call().await.unwrap(), Ok(()));
    assert_eq!(builds.load(Ordering::SeqCst), 3, "a success is kept");
}

/// Zed starts the server in its working folder, where the project can be
/// created or repaired later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_created_or_repaired_after_the_first_call_is_indexed() {
    let manifest = r#"{"id":"00000000-0000-0000-0000-000000000003","name":"Later",
        "publisher":"Test","version":"1.0.0.0","idRanges":[{"from":50100,"to":50199}]}"#;
    for explicit in [false, true] {
        let folder = tempfile::TempDir::new().unwrap();
        let app_json = folder.path().join("app.json");
        std::fs::write(folder.path().join("A.al"), "codeunit 50100 A { }").unwrap();
        let workspace = ws();
        let index = McpIndex::for_project(
            Arc::clone(&workspace),
            folder.path().to_path_buf(),
            explicit,
        );
        // Without `--project` a folder with no manifest is refused. With it,
        // its files are indexed and there is no project to allocate from.
        assert_eq!(index.ensure().await.is_ok(), explicit);

        std::fs::write(&app_json, r#"{"name":"#).unwrap();
        let broken = index.ensure().await.expect_err("a manifest cut short");
        assert!(broken.contains("could not be indexed"), "{broken}");

        std::fs::write(&app_json, manifest).unwrap();
        index.ensure().await.expect("the repaired manifest is read");
        let answer = handle_mcp_message(
            &workspace,
            &Notify::new(),
            serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params": {"name": "al_freeids", "arguments": {"kind": "codeunit"}}
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            answer["result"]["structuredContent"]["result"]["nextFree"], 50101,
            "{answer}"
        );
    }
}

/// A project over the file limit answers with the reason, at the first call and
/// after an index was built, and answers again when the files are back under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_back_under_the_file_limit_is_indexed_without_a_restart() {
    let folder = tempfile::TempDir::new().unwrap();
    std::fs::write(
        folder.path().join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000003","name":"Many",
            "publisher":"Test","version":"1.0.0.0","idRanges":[{"from":50100,"to":50199}]}"#,
    )
    .unwrap();
    std::fs::write(folder.path().join("A.al"), "codeunit 50100 A { }").unwrap();
    for file in 1..al_source::file_index::MAX_WORKSPACE_FILES {
        std::fs::write(folder.path().join(format!("{file}.al")), "").unwrap();
    }
    let extra = folder.path().join("Extra.al");
    std::fs::write(&extra, "codeunit 50101 Extra { }").unwrap();

    let workspace = ws();
    let index = McpIndex::for_project(Arc::clone(&workspace), folder.path().to_path_buf(), true);
    let mut pipe = start_server_with(workspace, permits(MAX_MCP_CALLS_IN_FLIGHT), index);
    handshake(&mut pipe).await;
    let mut id = 10;
    for (step, over) in [
        ("cold", true),
        ("repaired", false),
        ("warm", true),
        ("back", false),
    ] {
        if over {
            std::fs::write(&extra, "codeunit 50101 Extra { }").unwrap();
        } else {
            std::fs::remove_file(&extra).unwrap();
        }
        id += 1;
        send(
            &mut pipe.input,
            serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "al_freeids", "arguments": {"kind": "codeunit"}}
            }),
        )
        .await;
        let answer = answer_to(&mut pipe.output, id).await;
        let content = &answer["result"]["structuredContent"];
        if over {
            let error = content["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("more than 10000 .al files"),
                "{step}: {answer}"
            );
        } else {
            assert_eq!(content["result"]["nextFree"], 50101, "{step}: {answer}");
        }
    }
    finish(pipe).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_without_app_json_indexes_nothing() {
    let folder = tempfile::TempDir::new().unwrap();
    let nested = folder.path().join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("A.al"), "codeunit 50100 A { }").unwrap();
    // An app.json below the folder does not count: only the folder and the
    // folders above it are looked at.
    let child = folder.path().join("child");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(
        child.join("app.json"),
        serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000003",
            "name": "Child",
            "publisher": "Test",
            "version": "1.0.0.0"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(child.join("B.al"), "codeunit 50101 B { }").unwrap();
    if folder
        .path()
        .ancestors()
        .any(|dir| dir.join("app.json").is_file())
    {
        // A stray app.json above the temporary folder would make it a project.
        return;
    }
    let workspace = ws();
    let index = McpIndex::for_project(Arc::clone(&workspace), folder.path().to_path_buf(), false);
    let mut pipe = start_server_with(
        Arc::clone(&workspace),
        permits(MAX_MCP_CALLS_IN_FLIGHT),
        index,
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, status_call(5)).await;
    let answer = answer_to(&mut pipe.output, 5).await;
    assert_eq!(answer["result"]["isError"], true, "got {answer}");
    let text = answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("no AL project was found"), "got {text}");
    assert_eq!(workspace.file_index.files.len(), 0, "files were indexed");
    assert!(workspace.project.read().await.is_none());
    finish(pipe).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_is_indexed_on_the_first_call_and_not_before() {
    let folder = tempfile::TempDir::new().unwrap();
    std::fs::write(
        folder.path().join("app.json"),
        serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000002",
            "name": "Lazy",
            "publisher": "Test",
            "version": "1.0.0.0"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(folder.path().join("A.al"), "codeunit 50100 A { }").unwrap();
    let workspace = ws();
    let index = McpIndex::for_project(Arc::clone(&workspace), folder.path().to_path_buf(), false);
    let mut pipe = start_server_with(
        Arc::clone(&workspace),
        permits(MAX_MCP_CALLS_IN_FLIGHT),
        index,
    );
    handshake(&mut pipe).await;
    send(&mut pipe.input, tools_list(2)).await;
    answer_to(&mut pipe.output, 2).await;
    assert_eq!(
        workspace.file_index.files.len(),
        0,
        "indexed before a tool call"
    );
    assert!(workspace.project.read().await.is_none());

    send(&mut pipe.input, status_call(3)).await;
    let answer = answer_to(&mut pipe.output, 3).await;
    assert_ne!(answer["result"]["isError"], true, "got {answer}");
    assert_eq!(workspace.file_index.files.len(), 1);
    assert!(workspace.project.read().await.is_some());
    finish(pipe).await;
}

fn object_call(id: u64) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "al_call", "arguments": {"method": "object", "params": {"name": "A"}}}
    })
}

/// A cancel aborts the call task, but blocking work that has started runs on.
/// The slot stays taken until that work returns, so at most 8 calls run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eight_cancelled_calls_hold_eight_slots_until_their_work_ends() {
    let workspace = ws();
    let call_permits = permits(MAX_MCP_CALLS_IN_FLIGHT);
    let pause = crate::server::cancel::test_pause::pause_work_of(&call_permits);
    let mut pipe = start_server(Arc::clone(&workspace), Arc::clone(&call_permits));
    handshake(&mut pipe).await;
    let calls = MAX_MCP_CALLS_IN_FLIGHT as u64;
    for id in 1..=calls {
        send(&mut pipe.input, object_call(id)).await;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while pause.arrived() < MAX_MCP_CALLS_IN_FLIGHT {
        assert!(
            std::time::Instant::now() < deadline,
            "only {} calls reached their blocking work",
            pause.arrived()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    for id in 1..=calls {
        send(&mut pipe.input, cancelled(id)).await;
    }
    send(&mut pipe.input, ping(99)).await;
    answer_to(&mut pipe.output, 99).await;
    assert_eq!(
        call_permits.available_permits(),
        0,
        "a cancelled call gave up its slot while its work ran"
    );

    drop(pause);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while call_permits.available_permits() != MAX_MCP_CALLS_IN_FLIGHT {
        assert!(
            std::time::Instant::now() < deadline,
            "the slots did not come back after the work ended"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let frames = finish(pipe).await;
    assert!(
        frames
            .iter()
            .all(|frame| !(1..=calls).any(|id| frame["id"] == id)),
        "a cancelled call answered: {frames:?}"
    );
}
