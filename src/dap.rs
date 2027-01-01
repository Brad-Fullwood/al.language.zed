use serde_json::{json, Value};
use zed_extension_api as zed;

/// The adapter's own rules for the session kind, so a malformed configuration
/// fails here before al-lsp starts.
#[path = "../crates/al-dap/src/dap/request_mode.rs"]
mod request_mode;
use request_mode::RequestMode;

// The registry companion must not claim the local editor's adapter name.
const ADAPTER_ID: &str = if cfg!(al_full_editor) {
    "al"
} else {
    "al-debugger"
};

/// Parse a debug task before constructing the adapter command.
fn parse_debug_task_config(raw: &str) -> zed::Result<Value> {
    let config_json: Value = serde_json::from_str(raw).map_err(|e| {
        format!(
            "AL DAP: failed to parse debug task configuration as JSON: {e}. \
             Check the launch.json entry for syntax errors."
        )
    })?;
    if !config_json.is_object() {
        return Err("AL DAP: debug task configuration must be a JSON object".to_string());
    }
    Ok(config_json)
}

/// Add `label` to a debug task configuration that has no `label` key. The
/// adapter takes the scenario name from `label`, and Zed keeps the task label
/// outside `config.config`, so it must be copied in here. An existing `label`
/// is kept as written.
fn with_label(mut config_json: Value, label: &str) -> Value {
    if let Some(object) = config_json.as_object_mut() {
        object
            .entry("label")
            .or_insert_with(|| Value::String(label.to_string()));
    }
    config_json
}

/// Build the DAP binary configuration for the AL debug adapter.
///
/// `al_lsp_path` is the resolved binary path from the resolution chain
/// (managed `dev/` copy → in-memory session cache → GitHub release, which reuses
/// an on-disk copy of this version) performed by the caller.
/// al-lsp's `--dap` mode runs the native DAP server over stdio. Zed
/// communicates with it using the DAP protocol for breakpoints, stepping, etc.
///
/// A downloaded al-lsp release is found as a path relative to the extension's
/// work folder, which is the extension's current directory. Zed resolves such
/// a path for a language server, but starts a debug adapter with `cwd` set to
/// the project, where the relative path does not exist (ENOENT). Join it onto
/// `work_dir` so the adapter starts from any `cwd`.
pub fn absolute_adapter_path(path: String, work_dir: Option<&std::path::Path>) -> String {
    match work_dir {
        Some(dir) if std::path::Path::new(&path).is_relative() => {
            dir.join(&path).to_string_lossy().into_owned()
        }
        _ => path,
    }
}

/// `user_settings` is the `lsp."al-lsp".settings` object. The native adapter
/// (`--dap`) is the default; `al.useOfficialDap: true` opts into Microsoft's
/// EditorServices.Host proxy (`--dap-legacy`) - see `resolve_dap_backend_flag`.
pub fn build_dap_binary(
    config: zed::DebugTaskDefinition,
    al_lsp_path: String,
    workspace_path: String,
    user_settings: Option<&Value>,
) -> zed::Result<zed::DebugAdapterBinary> {
    let config_json = parse_debug_task_config(&config.config)?;
    let request = dap_request_kind(config_json.clone())?;
    let configuration = serde_json::to_string(&with_label(config_json, &config.label))
        .map_err(|error| format!("AL DAP: cannot serialize debug task configuration: {error}"))?;

    let backend_flag = crate::settings::resolve_dap_backend_flag(user_settings);
    // `al-lsp --dap`/`--dap-legacy` take no launch-config CLI flags: the
    // native adapter reads its project root from the process `cwd` (set
    // below) and all BC connection/launch settings (`server`, `launchBrowser`,
    // etc.) arrive over the DAP protocol itself, from `request_args` /
    // `config.config` — see `BcDebugConfig::from_dap_args`. `/projectRoot:`
    // is kept only because `cwd` already makes it redundant, not load-bearing;
    // there used to be `/server:`/`/browser:` flags here too, but al-lsp never
    // parsed them (and `"browser"` was never even a real schema key — the real
    // one is `launchBrowser`), so they were pure dead plumbing. Removed.
    let args = crate::dev_binary::with_extension_build(
        vec![
            backend_flag.to_string(),
            format!("/projectRoot:{}", workspace_path),
        ],
        crate::dev_binary::EXTENSION_BUILD,
    );

    let mut envs = Vec::new();
    let compile_settings = crate::settings::compile_settings_for_child(user_settings);
    if compile_settings
        .as_object()
        .is_some_and(|settings| !settings.is_empty())
    {
        envs.push((
            "AL_DAP_SETTINGS_JSON".to_string(),
            serde_json::to_string(&compile_settings)
                .map_err(|error| format!("AL DAP: cannot serialize compile settings: {error}"))?,
        ));
    }
    envs.extend(crate::settings::child_env(user_settings, &workspace_path));

    Ok(zed::DebugAdapterBinary {
        command: Some(al_lsp_path),
        arguments: args,
        envs,
        cwd: Some(workspace_path),
        connection: None,
        request_args: zed::StartDebuggingRequestArguments {
            configuration,
            request,
        },
    })
}

pub fn dap_request_kind(config: Value) -> zed::Result<zed::StartDebuggingRequestArgumentsRequest> {
    let command = request_mode::requested_command(&config);
    let mode = command.and_then(|command| request_mode::request_mode(command, &config));
    match mode.map_err(|error| format!("AL DAP: {error}"))? {
        RequestMode::Attach | RequestMode::Capture => {
            Ok(zed::StartDebuggingRequestArgumentsRequest::Attach)
        }
        RequestMode::Launch | RequestMode::Replay => {
            Ok(zed::StartDebuggingRequestArgumentsRequest::Launch)
        }
    }
}

pub fn dap_config_to_scenario(config: zed::DebugConfig) -> zed::Result<zed::DebugScenario> {
    let mut al_config = serde_json::Map::new();

    // `adapter` and `label` are the schema's *required* properties
    // (for either package) — `type`/`name`/`projectDir` are not
    // declared there at all (and `projectDir` is never parsed by
    // `BcDebugConfig::from_dap_args`), so a scenario built from those instead
    // failed schema validation on the "new debug session" flow.
    al_config.insert("adapter".to_string(), json!(ADAPTER_ID));
    al_config.insert("label".to_string(), json!(config.label));

    match &config.request {
        zed::DebugRequest::Launch(launch) => {
            al_config.insert("request".to_string(), json!("launch"));
            if !launch.program.is_empty() {
                al_config.insert("server".to_string(), json!(launch.program));
            }
            // Launch-only defaults — not applicable when attaching to a running session.
            al_config.insert("breakOnError".to_string(), json!(true));
            al_config.insert("launchBrowser".to_string(), json!(true));
            al_config.insert("authentication".to_string(), json!("MicrosoftEntraID"));
            al_config.insert("environmentType".to_string(), json!("OnPrem"));
        }
        zed::DebugRequest::Attach(_) => {
            al_config.insert("request".to_string(), json!("attach"));
        }
    }

    // The native launch request already performs the verified build and atomic
    // artifact selection before publishing. Adding a shell build task here
    // duplicated that work and, on fresh gallery installs, referenced a bare
    // `al-explorer` that was not on the user's PATH. Attach never builds
    // either, so both request kinds intentionally leave `build` empty.
    let build = None;

    Ok(zed::DebugScenario {
        label: config.label,
        adapter: ADAPTER_ID.to_string(),
        build,
        config: Value::Object(al_config).to_string(),
        tcp_connection: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(al_full_editor)]
    const DEBUG_SCHEMA: &str = include_str!("../debug_adapter_schemas/al.json");
    #[cfg(not(al_full_editor))]
    const DEBUG_SCHEMA: &str =
        include_str!("../extensions/al-debugger/debug_adapter_schemas/al-debugger.json");

    #[test]
    fn debug_task_uses_the_verified_binary_and_only_adapter_settings() {
        let task = |config: Value, settings: Option<&Value>| {
            build_dap_binary(
                zed::DebugTaskDefinition {
                    adapter: ADAPTER_ID.into(),
                    label: "Replay".into(),
                    config: config.to_string(),
                    tcp_connection: None,
                },
                "/verified/al-lsp".into(),
                "/project".into(),
                settings,
            )
        };
        let replay = json!({"request": "launch", "snapshotFileName": "trace.zip"});
        let settings = json!({
            "al.useOfficialLsp": true,
            "al.useOfficialDap": "true",
            "al.packageCachePath": "cache",
            "binary": {"path": "./other"}
        });
        let binary = task(replay.clone(), Some(&settings)).unwrap();
        assert_eq!(binary.command.as_deref(), Some("/verified/al-lsp"));
        assert_eq!(binary.cwd.as_deref(), Some("/project"));
        assert_eq!(binary.arguments[0], "--dap");
        assert_eq!(
            binary.envs,
            vec![(
                "AL_DAP_SETTINGS_JSON".into(),
                r#"{"packageCachePath":"cache"}"#.into()
            )]
        );
        let config: Value = serde_json::from_str(&binary.request_args.configuration).unwrap();
        assert_eq!(config, with_label(replay, "Replay"));
        let legacy = task(
            json!({"request":"attach"}),
            Some(&json!({"al.useOfficialDap":true})),
        )
        .unwrap();
        assert_eq!(legacy.arguments[0], "--dap-legacy");
        assert!(task(
            json!({"request":"attach","snapshotFileName":"trace.zip"}),
            None
        )
        .is_err());
    }

    #[test]
    fn a_downloaded_relative_adapter_path_is_joined_onto_the_work_folder() {
        let work = std::path::Path::new("/ext/work");
        assert_eq!(
            absolute_adapter_path("al-lsp-v0.4.0/al-lsp".to_string(), Some(work)),
            "/ext/work/al-lsp-v0.4.0/al-lsp"
        );
        assert_eq!(
            absolute_adapter_path("/usr/bin/al-lsp".to_string(), Some(work)),
            "/usr/bin/al-lsp"
        );
        assert_eq!(absolute_adapter_path("al-lsp".to_string(), None), "al-lsp");
    }

    // ── dap_request_kind ────────────────────────────────────────────────

    #[test]
    fn dap_request_kind_defaults_to_launch_when_absent() {
        assert_eq!(
            dap_request_kind(json!({})).unwrap(),
            zed::StartDebuggingRequestArgumentsRequest::Launch
        );
    }

    #[test]
    fn dap_request_kind_maps_launch_and_attach() {
        assert_eq!(
            dap_request_kind(json!({ "request": "launch" })).unwrap(),
            zed::StartDebuggingRequestArgumentsRequest::Launch
        );
        assert_eq!(
            dap_request_kind(json!({ "request": "attach" })).unwrap(),
            zed::StartDebuggingRequestArgumentsRequest::Attach
        );
    }

    #[test]
    fn dap_request_kind_rejects_unknown_request_type() {
        let error = dap_request_kind(json!({ "request": "snapshot" })).unwrap_err();
        assert!(
            error.contains("unsupported request type") && error.contains("snapshot"),
            "unexpected error: {error}"
        );
    }

    // ── parse_debug_task_config / build_dap_binary error paths ─────────
    //
    // build_dap_binary itself needs a `zed::Worktree`, a WASM host resource
    // that cannot be constructed in a native unit test, so its error paths
    // are exercised through the pure helper it delegates to first.

    #[test]
    fn parse_debug_task_config_rejects_malformed_json() {
        let error = parse_debug_task_config("{not json").unwrap_err();
        assert!(
            error.contains("failed to parse debug task configuration as JSON"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn parse_debug_task_config_rejects_non_object_json() {
        let error = parse_debug_task_config("[1, 2, 3]").unwrap_err();
        assert_eq!(
            error,
            "AL DAP: debug task configuration must be a JSON object"
        );
    }

    #[test]
    fn parse_debug_task_config_accepts_a_well_formed_object() {
        let config = parse_debug_task_config(r#"{"request": "launch"}"#).unwrap();
        assert!(config.is_object());
        assert_eq!(
            dap_request_kind(config).unwrap(),
            zed::StartDebuggingRequestArgumentsRequest::Launch
        );
    }

    // ── dap_config_to_scenario ───────────────────────────────────────────

    fn launch_config(label: &str, program: &str) -> zed::DebugConfig {
        zed::DebugConfig {
            label: label.to_string(),
            adapter: ADAPTER_ID.to_string(),
            request: zed::DebugRequest::Launch(zed::LaunchRequest {
                program: program.to_string(),
                cwd: None,
                args: Vec::new(),
                envs: Vec::new(),
            }),
            stop_on_entry: None,
        }
    }

    fn attach_config(label: &str) -> zed::DebugConfig {
        zed::DebugConfig {
            label: label.to_string(),
            adapter: ADAPTER_ID.to_string(),
            request: zed::DebugRequest::Attach(zed::AttachRequest { process_id: None }),
            stop_on_entry: None,
        }
    }

    /// Every key the scenario emits must be one the shipped debug schema
    /// actually declares — this is what regressed when the scenario emitted
    /// `type`/`name`/`projectDir` instead of the schema's required
    /// `adapter`/`label`.
    fn assert_scenario_validates_against_schema(scenario: &zed::DebugScenario) {
        let schema: Value = serde_json::from_str(DEBUG_SCHEMA).unwrap();
        assert_eq!(schema["properties"]["adapter"]["const"], ADAPTER_ID);
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let known_keys: std::collections::BTreeSet<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();

        let config: Value = serde_json::from_str(&scenario.config).unwrap();
        let config_obj = config.as_object().unwrap();

        for key in &required {
            assert!(
                config_obj.contains_key(*key),
                "scenario config is missing schema-required key {key:?}: {}",
                scenario.config
            );
        }
        for key in config_obj.keys() {
            assert!(
                known_keys.contains(key.as_str()),
                "scenario config emits {key:?}, which the adapter schema does not declare: {}",
                scenario.config
            );
        }
    }

    #[test]
    fn dap_config_to_scenario_launch_validates_against_schema() {
        let scenario =
            dap_config_to_scenario(launch_config("My Session", "http://bcserver")).unwrap();
        assert_eq!(scenario.label, "My Session");
        assert_eq!(scenario.adapter, ADAPTER_ID);
        assert!(scenario.build.is_none());
        assert_scenario_validates_against_schema(&scenario);

        let config: Value = serde_json::from_str(&scenario.config).unwrap();
        assert_eq!(config["adapter"], json!(ADAPTER_ID));
        assert_eq!(config["label"], json!("My Session"));
        assert_eq!(config["request"], json!("launch"));
        assert_eq!(config["server"], json!("http://bcserver"));
        // Dropped dead keys: neither is declared by the schema.
        assert!(config.get("type").is_none());
        assert!(config.get("name").is_none());
        assert!(config.get("projectDir").is_none());
    }

    #[test]
    fn dap_config_to_scenario_launch_omits_server_when_program_is_empty() {
        let scenario = dap_config_to_scenario(launch_config("Empty Program", "")).unwrap();
        let config: Value = serde_json::from_str(&scenario.config).unwrap();
        assert!(config.get("server").is_none());
    }

    #[test]
    fn dap_config_to_scenario_attach_validates_against_schema() {
        let scenario = dap_config_to_scenario(attach_config("Attach Session")).unwrap();
        assert_eq!(scenario.label, "Attach Session");
        assert!(scenario.build.is_none());
        assert_scenario_validates_against_schema(&scenario);

        let config: Value = serde_json::from_str(&scenario.config).unwrap();
        assert_eq!(config["adapter"], json!(ADAPTER_ID));
        assert_eq!(config["request"], json!("attach"));
        // Launch-only defaults must not leak into an attach scenario.
        assert!(config.get("launchBrowser").is_none());
        assert!(config.get("breakOnError").is_none());
    }

    // ── snapshot capture and replay configurations ───────────────────────

    /// The two `.zed/debug.json` shapes that use snapshots. Zed passes the
    /// configuration through untouched, so only the request kind and the schema
    /// matter here.
    fn snapshot_configs() -> [(Value, zed::StartDebuggingRequestArgumentsRequest); 2] {
        [
            (
                json!({
                    "adapter": ADAPTER_ID,
                    "label": "Capture next web client session",
                    "request": "attach",
                    "snapshot": "capture",
                    "breakOnNext": "WebClient",
                    "userId": "ALICE",
                    "snapshotVerbosity": "SnapPoint",
                    "snapshotOutputPath": ".snapshots",
                    "environmentType": "Sandbox",
                    "environmentName": "Dev",
                    "snapshotPort": 7083,
                    "allowProduction": false,
                }),
                zed::StartDebuggingRequestArgumentsRequest::Attach,
            ),
            (
                json!({
                    "adapter": ADAPTER_ID,
                    "label": "Replay a snapshot",
                    "request": "launch",
                    "snapshotFileName": ".snapshots/example.zip",
                }),
                zed::StartDebuggingRequestArgumentsRequest::Launch,
            ),
        ]
    }

    #[test]
    fn dap_request_kind_passes_a_capture_attach_and_a_replay_launch() {
        for (config, expected) in snapshot_configs() {
            assert_eq!(dap_request_kind(config).unwrap(), expected);
        }
    }

    #[test]
    fn dap_request_kind_rejects_a_malformed_session_kind() {
        for config in [
            json!({ "request": false }),
            json!({ "request": "" }),
            json!({ "request": "launch", "snapshotFileName": false }),
            json!({ "request": "launch", "snapshotFileName": "" }),
            json!({ "request": "attach", "snapshotFileName": "a.zip" }),
            json!({ "request": "attach", "snapshot": false }),
            json!({ "request": "launch", "snapshot": "capture" }),
        ] {
            let error = dap_request_kind(config.clone()).expect_err(&config.to_string());
            assert!(error.starts_with("AL DAP: "), "{error}");
        }
    }

    #[test]
    fn snapshot_configurations_use_only_fields_the_schema_declares() {
        let schema: Value = serde_json::from_str(DEBUG_SCHEMA).unwrap();
        assert_eq!(schema["properties"]["adapter"]["const"], ADAPTER_ID);
        let known = schema["properties"].as_object().unwrap();
        for (config, _) in snapshot_configs() {
            for key in config.as_object().unwrap().keys() {
                assert!(known.contains_key(key), "{key:?} is not declared");
            }
        }
        assert_eq!(known["snapshot"]["enum"], json!(["capture"]));
        assert_eq!(
            known["snapshotVerbosity"]["enum"],
            json!(["SnapPoint", "Full"])
        );
        assert_eq!(known["snapshotVerbosity"]["default"], json!("SnapPoint"));
    }

    #[test]
    fn a_snapshot_request_kind_stays_unsupported() {
        // Capture is `attach` with `snapshot: capture`, never a request of its own.
        let error =
            dap_request_kind(json!({ "request": "snapshot", "snapshot": "capture" })).unwrap_err();
        assert!(error.contains("unsupported request type"), "{error}");
    }

    #[test]
    fn build_args_carry_the_label() {
        let labelled = with_label(json!({ "request": "attach" }), "Capture sandbox");
        assert_eq!(labelled["label"], json!("Capture sandbox"));

        let kept = with_label(
            json!({ "request": "attach", "label": "Written label" }),
            "Task label",
        );
        assert_eq!(kept["label"], json!("Written label"));
    }
}
