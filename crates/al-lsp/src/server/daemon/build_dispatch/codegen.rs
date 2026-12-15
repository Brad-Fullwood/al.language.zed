//! Code-generation dispatchers — permissions, new-project, generate, error-codes, types.

use super::super::{extract_i32, invalid_params, optional_non_empty_string, rpc_error};
use super::serialized_response;
use al_analysis::queries::free_ids::{free_ids, FreeIdsError, FreeIdsQuery};
use al_protocol::jsonrpc::{error_codes, Response, RpcError};
use al_syntax::IdentifierText;
use al_workspace::Workspace;

pub(in crate::server::daemon) fn dispatch_permissions(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let format = match params.get("format") {
        None => "al",
        Some(value) => match value.as_str() {
            Some(format @ ("al" | "xml")) => format,
            _ => {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'format' must be 'al' or 'xml'",
                );
            }
        },
    };

    let name = match params.get("name") {
        None => "Generated Permissions",
        Some(value) => match value.as_str().filter(|name| !name.trim().is_empty()) {
            Some(name) => name,
            None => {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'name' must be a non-empty string",
                );
            }
        },
    };
    // AL object IDs are i32 in BC metadata; reject out-of-range values rather
    // than letting render_al emit an ID that BC would silently truncate/wrap.
    let perm_id: i64 = match params.get("id") {
        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
            Some(n) => i64::from(n),
            None => {
                return rpc_error(id, error_codes::INVALID_PARAMS, "id out of range");
            }
        },
        None => 50100,
    };
    let role_id = match params.get("roleId") {
        None => "GENERATED",
        Some(value) => match value.as_str().filter(|role_id| !role_id.trim().is_empty()) {
            Some(role_id) => role_id,
            None => {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'roleId' must be a non-empty string",
                );
            }
        },
    };
    let collection = match al_analysis::permissions::collect_permissions(workspace) {
        Ok(collection) => collection,
        Err(error) => {
            return rpc_error(
                id,
                error_codes::INTERNAL_ERROR,
                &format!("permission generation refused incomplete workspace input: {error}"),
            );
        }
    };
    let entries = collection.entries;
    // Files that could not contribute an entry travel with the result: the set
    // is usable, and the caller can see which sources it does not cover.
    let skipped: Vec<serde_json::Value> = collection
        .skipped
        .iter()
        .map(|skip| {
            serde_json::json!({
                "path": skip.path.to_string_lossy(),
                "reason": skip.reason,
            })
        })
        .collect();

    let (format_name, output) = match format {
        "xml" => match al_analysis::permissions::render_xml(&entries, role_id, name) {
            Ok(xml) => ("xml", xml),
            Err(error) => {
                return rpc_error(id, error_codes::INVALID_PARAMS, &error.to_string());
            }
        },
        _ => (
            "al",
            al_analysis::permissions::render_al(&entries, perm_id, name),
        ),
    };
    Response {
        id,
        result: Some(serde_json::json!({
            "format": format_name,
            "content": output,
            "objectCount": entries.len(),
            "skipped": skipped,
        })),
        error: None,
        ..Default::default()
    }
}
pub(in crate::server::daemon) fn dispatch_new_project(
    workspace: &al_workspace::Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let dir = match params.get("dir").and_then(|v| v.as_str()) {
        Some(d) => std::path::PathBuf::from(d),
        None => {
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INVALID_PARAMS,
                    message: "Missing 'dir' parameter".to_string(),
                }),
                ..Default::default()
            };
        }
    };
    // A relative path would resolve against the daemon process cwd, which
    // outlives the shell that started the daemon and is not the project.
    // Traversal is handled separately, by the containment check below.
    if !dir.is_absolute() {
        return Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INVALID_PARAMS,
                message: "'dir' must be an absolute path".to_string(),
            }),
            ..Default::default()
        };
    }
    // Scaffolding writes app.json, src/ and .vscode/ under `dir`, so an
    // unconstrained `dir` creates files anywhere the daemon's user can write.
    // The package folders a trusted project reads from are left out too.
    let dir = match crate::server::daemon::containment::resolve_write_param_within_project(
        workspace, "dir", &dir,
    ) {
        Ok(dir) => dir,
        Err(rejection) => return rejection.into_response(id),
    };

    let invalid = |message: String| Response {
        id,
        result: None,
        error: Some(RpcError {
            code: error_codes::INVALID_PARAMS,
            message,
        }),
        ..Default::default()
    };
    let optional_string = |key: &str, default: &str| -> Result<String, String> {
        match params.get(key) {
            Some(value) => value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("'{key}' must be a string")),
            None => Ok(default.to_string()),
        }
    };

    let template = match params.get("template") {
        // Present but not a string is a malformed request, not an absent
        // field — reject it rather than silently falling back to the default.
        Some(v) => {
            let Some(t) = v.as_str() else {
                return invalid("'template' must be a string".to_string());
            };
            match t.parse::<al_analysis::scaffold::ProjectTemplate>() {
                Ok(tpl) => tpl,
                Err(msg) => return invalid(msg),
            }
        }
        None => al_analysis::scaffold::ProjectTemplate::default(),
    };

    let name = match optional_string("name", "MyApp") {
        Ok(value) => value,
        Err(message) => return invalid(message),
    };
    let publisher = match optional_string("publisher", "Default Publisher") {
        Ok(value) => value,
        Err(message) => return invalid(message),
    };
    let runtime = match optional_string("runtime", "17.0") {
        Ok(value) => value,
        Err(message) => return invalid(message),
    };
    if let Err(message) = al_analysis::scaffold::application_version_for_runtime(&runtime) {
        return invalid(message);
    }

    let mut config = al_analysis::scaffold::ScaffoldConfig {
        name,
        publisher,
        runtime,
        template,
        ..al_analysis::scaffold::ScaffoldConfig::default()
    };
    // `appId`, `tenant` and `environment` mirror the `new` flags.
    let optional_guid = |key: &str, what: &str| -> Result<Option<String>, String> {
        match params.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => {
                let text = value
                    .as_str()
                    .ok_or_else(|| format!("'{key}' must be a string"))?;
                al_analysis::scaffold::normalize_guid(text, what).map(Some)
            }
        }
    };
    match optional_guid("appId", "appId") {
        Ok(Some(app_id)) => config.id = app_id,
        Ok(None) => {}
        Err(message) => return invalid(message),
    }
    match optional_guid("tenant", "tenant") {
        Ok(tenant) => config.tenant = tenant,
        Err(message) => return invalid(message),
    }
    match params.get("environment") {
        None | Some(serde_json::Value::Null) => {}
        Some(value) => match value.as_str() {
            Some(text) => config.environment = Some(text.to_string()),
            None => return invalid("'environment' must be a string".to_string()),
        },
    }

    match al_analysis::scaffold::create_project(&dir, &config) {
        Ok(result) => serialized_response(id, &result, "new-project result"),
        Err(e) => Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INTERNAL_ERROR,
                message: e,
            }),
            ..Default::default()
        },
    }
}
pub(in crate::server::daemon) async fn dispatch_error_codes(
    workspace: &Workspace,
    id: u64,
) -> Response {
    // Load the semantic catalog before reading the shared error-code index.
    crate::semantic::ensure_error_codes_loaded(workspace).await;
    // Sorted by code, so a page of `limit` and `offset` is the same in every
    // process.
    let mut codes: Vec<al_semantic::ErrorCodeInfo> = workspace
        .error_codes
        .iter()
        .map(|entry| entry.value().clone())
        .collect();
    codes.sort_unstable_by(|a, b| a.code.cmp(&b.code));
    let value: Vec<serde_json::Value> = codes
        .into_iter()
        .map(|code| {
            serde_json::json!({
                "code": code.code,
                "description": code.message,
                "severity": code.severity,
            })
        })
        .collect();
    Response {
        id,
        result: Some(serde_json::json!(value)),
        error: None,
        ..Default::default()
    }
}
pub(in crate::server::daemon) async fn dispatch_builtin_types(
    workspace: &Workspace,
    id: u64,
) -> Response {
    if let Err(error) = crate::semantic::ensure_builtins_loaded(workspace).await {
        return rpc_error(
            id,
            error_codes::INTERNAL_ERROR,
            &format!("built-in type catalog is unavailable: {error}"),
        );
    }
    let builtins = match workspace.builtins.read() {
        Ok(guard) => guard,
        Err(error) => {
            return rpc_error(
                id,
                error_codes::INTERNAL_ERROR,
                &format!("built-in type catalog lock is poisoned: {error}"),
            );
        }
    };
    let value: Vec<serde_json::Value> = builtins
        .iter()
        .map(|bt| {
            serde_json::json!({
                "name": bt.name,
                "methods": bt.methods.iter().map(|m| serde_json::json!({
                    "name": m.name,
                    "parameters": m.parameters.iter().map(|p| serde_json::json!({
                        "name": p.name,
                        "typeName": p.type_name,
                        "isVar": p.is_var,
                    })).collect::<Vec<_>>(),
                    "returnType": m.return_type,
                    "documentation": m.documentation,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Response {
        id,
        result: Some(serde_json::json!(value)),
        error: None,
        ..Default::default()
    }
}
pub(in crate::server::daemon) fn dispatch_setup(workspace: &Workspace, id: u64) -> Response {
    let report = crate::toolchain::doctor(workspace);
    serialized_response(id, &report, "setup report")
}
/// Last object ID of Microsoft's own range. Its object-range page assigns
/// 0-49,999 to the base application and 50,000-99,999 to customizations, and
/// PerTenantExtensionCop PTE0001 says the same, so 50000 is the first ID
/// generated code may take.
/// <https://learn.microsoft.com/dynamics365/business-central/dev-itpro/developer/devenv-object-ranges>
const MICROSOFT_ID_RANGE_END: i32 = 49_999;

/// The ID to generate with when the caller gave none: the first one free in
/// the project's `idRanges` for this kind. 50100 when the project has no
/// ranges or the kind has no object ID space, with a warning saying why. An
/// error while the source index is incomplete, as any ID could be in use.
fn default_object_id(
    workspace: &Workspace,
    project_root: Option<&std::path::Path>,
    kind: Option<al_symbols::ObjectKind>,
    warnings: &mut Vec<String>,
) -> Result<i32, FreeIdsError> {
    const FALLBACK: i32 = 50100;
    let (Some(root), Some(kind)) = (project_root, kind) else {
        return Ok(FALLBACK);
    };
    let query = FreeIdsQuery {
        kind: Some(kind),
        count: 1,
        ..Default::default()
    };
    Ok(match free_ids(workspace, Some(root), &query) {
        Ok(report) => match report.next_free.or_else(|| report.free.first().copied()) {
            Some(free) => i32::try_from(free).unwrap_or(FALLBACK),
            None => {
                warnings.extend(report.warnings);
                FALLBACK
            }
        },
        Err(error @ FreeIdsError::IncompleteIndex(_)) => return Err(error),
        Err(error) => {
            warnings.push(format!("used ID {FALLBACK}: {error}"));
            FALLBACK
        }
    })
}

/// A warning when `object_id` lies outside the `idRanges` app.json declares:
/// the compiler rejects such an object.
fn out_of_range_warning(project_root: &std::path::Path, object_id: i32) -> Option<String> {
    let ranges = al_analysis::queries::native_check::id_ranges_from_app_json(project_root).ok()?;
    let id = i64::from(object_id);
    if ranges.is_empty() || ranges.iter().any(|(from, to)| (*from..=*to).contains(&id)) {
        return None;
    }
    let declared = ranges
        .iter()
        .map(|(from, to)| format!("{from}-{to}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Object ID {object_id} is outside the idRanges in app.json ({declared}); the compiler \
         will reject it. Omit `id` to take the next free one."
    ))
}

fn with_warnings(mut result: serde_json::Value, warnings: &[String]) -> serde_json::Value {
    if !warnings.is_empty() {
        result["warnings"] = serde_json::json!(warnings);
    }
    result
}

/// The text parameters of `generate`. A key that is present has to hold a
/// value that the generators can use. Only an absent key gets the default.
struct GenerateParams<'a> {
    kind: &'a str,
    name: Option<&'a str>,
    table: &'a str,
    page_type: al_analysis::generators::PageType,
    subject: Option<&'a str>,
}

impl<'a> GenerateParams<'a> {
    fn read(params: &'a serde_json::Value) -> Result<Self, String> {
        let text = |key| optional_non_empty_string(params, key);
        let kind = text("kind")?.unwrap_or("page");
        if !matches!(kind, "page" | "report" | "test") {
            return Err(format!(
                "Unknown generate kind: {kind}. Use page, report, or test"
            ));
        }
        let name = text("name")?;
        if name.is_some_and(|name| name.contains(char::is_control)) {
            return Err("'name' must not contain a line break or control character".to_string());
        }
        Ok(Self {
            kind,
            name,
            table: text("table")?.unwrap_or(""),
            page_type: text("pageType")?.unwrap_or("List").parse()?,
            subject: text("subject")?,
        })
    }
}

pub(in crate::server::daemon) fn dispatch_generate(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let GenerateParams {
        kind,
        name,
        table: table_name,
        page_type,
        subject,
    } = match GenerateParams::read(params) {
        Ok(read) => read,
        Err(message) => return rpc_error(id, error_codes::INVALID_PARAMS, &message),
    };
    // Validate the object ID without silent truncation. `as i32` would wrap an
    // out-of-range wire value (e.g. i32::MAX + 1 → i32::MIN), which would then
    // bypass the object-ID conflict check below against a different ID than the
    // caller intended. Reject out-of-range IDs with INVALID_PARAMS instead.
    let target_kind = match kind {
        "page" => Some(al_symbols::ObjectKind::Page),
        "report" => Some(al_symbols::ObjectKind::Report),
        "test" => Some(al_symbols::ObjectKind::Codeunit),
        _ => None,
    };
    let project_root = super::super::project_root_with_wait(workspace)
        .ok()
        .flatten();
    let mut warnings = Vec::new();
    let object_id = match params.get("id") {
        None => match default_object_id(
            workspace,
            project_root.as_deref(),
            target_kind,
            &mut warnings,
        ) {
            Ok(free) => free,
            Err(error) => {
                return rpc_error(
                    id,
                    error_codes::INTERNAL_ERROR,
                    &format!("{error}, or pass an `id`"),
                )
            }
        },
        Some(_) => match extract_i32(params, "id") {
            Some(n) => n,
            None => return invalid_params(id),
        },
    };
    // An AL object ID is positive, and 1..=50000 is Microsoft's own range:
    // `al generate page --id -5` used to emit `page -5 "NewPage"`.
    if object_id <= 0 {
        return rpc_error(
            id,
            error_codes::INVALID_PARAMS,
            &format!("Object ID {object_id} is not valid: AL object IDs are positive"),
        );
    }
    if object_id <= MICROSOFT_ID_RANGE_END {
        return rpc_error(
            id,
            error_codes::INVALID_PARAMS,
            &format!(
                "Object ID {object_id} is inside Microsoft's reserved range \
                 (1-{MICROSOFT_ID_RANGE_END}) — pass an `id` from your own range"
            ),
        );
    }
    if let Some(warning) = project_root
        .as_deref()
        .and_then(|root| out_of_range_warning(root, object_id))
    {
        warnings.push(warning);
    }
    // Object-ID conflict check. The default of 50100 makes it
    // very easy for users to generate code that collides with an existing
    // object in the workspace. Refuse with a clear error so the offending
    // ID surfaces at generate time instead of at compile time. The check
    // is scoped to the same object kind — a Page 50100 and Table 50100 can
    // legitimately coexist in BC's ID space.
    if let Some(target_kind) = target_kind {
        let collisions = workspace.symbols.get_by_id(target_kind, object_id);
        if let Some(existing) = collisions.first() {
            return rpc_error(
                id,
                error_codes::INVALID_PARAMS,
                &format!(
                    "Object ID {object_id} ({kind}) already in use by '{}' — pass a different `id` to scaffold",
                    existing.name
                ),
            );
        }
    }

    // workspace tables (with their fields) only enter the
    // SymbolIndex via the call-graph enrichment pass — trigger the cached
    // build first so scaffolding works against the user's own tables.
    let table_entry = if !table_name.is_empty() {
        if let Err(error) = workspace.get_or_build_call_graph() {
            return rpc_error(
                id,
                error_codes::INTERNAL_ERROR,
                &format!("code generation could not build a complete workspace graph: {error}"),
            );
        }
        workspace
            .symbols
            .search(table_name, 10)
            .into_iter()
            .find(|e| e.kind == al_symbols::ObjectKind::Table && e.name.is_identifier(table_name))
    } else {
        None
    };

    match kind {
        "page" => {
            let page_name = name.unwrap_or("NewPage").to_string();
            let Some(source) = table_entry else {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    &format!("Table '{}' not found in symbol index", table_name),
                );
            };
            let config = al_analysis::generators::GeneratePageConfig {
                object_id,
                page_name,
                page_type,
                source_table: (*source).clone(),
            };
            let code = al_analysis::generators::generate_page(&config);
            Response {
                id,
                result: Some(with_warnings(
                    serde_json::json!({ "code": code, "kind": "page" }),
                    &warnings,
                )),
                error: None,
                ..Default::default()
            }
        }
        "report" => {
            let report_name = name.unwrap_or("NewReport").to_string();
            let Some(source) = table_entry else {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    &format!("Table '{}' not found in symbol index", table_name),
                );
            };
            let config = al_analysis::generators::GenerateReportConfig {
                object_id,
                report_name,
                source_table: (*source).clone(),
            };
            let code = al_analysis::generators::generate_report(&config);
            Response {
                id,
                result: Some(with_warnings(
                    serde_json::json!({ "code": code, "kind": "report" }),
                    &warnings,
                )),
                error: None,
                ..Default::default()
            }
        }
        "test" => {
            let test_name = name.unwrap_or("NewTests").to_string();
            let Some(subject_name) = subject else {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "Test generation requires a subject codeunit",
                );
            };
            if let Err(error) = workspace.get_or_build_call_graph() {
                return rpc_error(
                    id,
                    error_codes::INTERNAL_ERROR,
                    &format!("test generation could not build a complete workspace graph: {error}"),
                );
            }
            let Some(subject) =
                workspace
                    .symbols
                    .search(subject_name, 10)
                    .into_iter()
                    .find(|entry| {
                        entry.kind == al_symbols::ObjectKind::Codeunit
                            && entry.name.is_identifier(subject_name)
                    })
            else {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    &format!("Subject codeunit '{subject_name}' not found in symbol index"),
                );
            };
            let config = al_analysis::generators::GenerateTestConfig {
                object_id,
                test_name,
                subject: Some((*subject).clone()),
            };
            let code = al_analysis::generators::generate_test(&config);
            Response {
                id,
                result: Some(with_warnings(
                    serde_json::json!({ "code": code, "kind": "test" }),
                    &warnings,
                )),
                error: None,
                ..Default::default()
            }
        }
        other => Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INVALID_PARAMS,
                message: format!("Unknown generate kind: {other}. Use page, report, or test"),
            }),
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_protocol::jsonrpc::error_codes;
    use al_workspace::Workspace;

    fn empty_ws() -> Workspace {
        Workspace::new()
    }

    /// A workspace whose project root is `root`, so `newProject` can scaffold
    /// inside it.
    fn ws_rooted_at(root: &std::path::Path) -> Workspace {
        let workspace = Workspace::new();
        crate::server::daemon::set_test_project_root(&workspace, root);
        workspace
    }

    #[test]
    fn dispatch_new_project_takes_app_id_tenant_and_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = ws_rooted_at(tmp.path());
        let dir = tmp.path().join("cloud");
        let resp = dispatch_new_project(
            &ws,
            1,
            &serde_json::json!({
                "dir": dir.to_str().unwrap(),
                "appId": "11111111-2222-3333-4444-555555555555",
                "tenant": "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d",
                "environment": "Sandbox",
            }),
        );
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let app: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("app.json")).unwrap()).unwrap();
        assert_eq!(app["id"], "11111111-2222-3333-4444-555555555555");
        let launch: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".vscode/launch.json")).unwrap(),
        )
        .unwrap();
        for entry in launch["configurations"].as_array().unwrap() {
            assert_eq!(entry["tenant"], "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d");
            assert_eq!(entry["environmentName"], "Sandbox");
        }

        let bad = dispatch_new_project(
            &ws,
            2,
            &serde_json::json!({
                "dir": tmp.path().join("bad").to_str().unwrap(),
                "appId": "not-a-guid",
            }),
        );
        let err = bad.error.expect("a malformed appId is rejected");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(!tmp.path().join("bad").exists());
    }

    #[test]
    fn dispatch_new_project_honors_template_and_rejects_invalid() {
        // Regression: the `template` param was dropped, so
        // every `al new` produced the Default scaffold and invalid templates
        // were silently accepted.
        let tmp = tempfile::tempdir().unwrap();
        let ws = ws_rooted_at(tmp.path());
        let dir = tmp.path().join("proj");
        let resp = dispatch_new_project(
            &ws,
            1,
            &serde_json::json!({
                "dir": dir.to_str().unwrap(),
                "name": "Foo",
                "template": "test",
            }),
        );
        assert!(
            resp.error.is_none(),
            "test template must succeed: {:?}",
            resp.error
        );
        assert!(
            dir.join("src").join("Test.Codeunit.al").exists(),
            "the `test` template must scaffold a test codeunit (not the Default HelloWorld)"
        );

        let bad = dispatch_new_project(
            &ws,
            2,
            &serde_json::json!({
                "dir": tmp.path().join("proj2").to_str().unwrap(),
                "name": "Bar",
                "template": "nope",
            }),
        );
        let err = bad
            .error
            .expect("invalid template must error, not default silently");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("nope"), "msg: {}", err.message);

        // Present-but-non-string `template` is a malformed request, not an
        // absent field: it must be rejected, not silently defaulted.
        let wrong_type = dispatch_new_project(
            &ws,
            3,
            &serde_json::json!({
                "dir": tmp.path().join("proj3").to_str().unwrap(),
                "name": "Baz",
                "template": 42,
            }),
        );
        let err = wrong_type
            .error
            .expect("non-string template must error, not default silently");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
    }

    /// 50000 is the first ID a customization may use: Microsoft's object-range
    /// page assigns 0-49,999 to the base application and 50,000-99,999 to
    /// customizations, and PerTenantExtensionCop PTE0001 says the same.
    /// The guard refused it.
    #[test]
    fn dispatch_generate_accepts_the_first_customization_object_id() {
        let ws = empty_ws();
        let response = dispatch_generate(
            &ws,
            1,
            &serde_json::json!({ "kind": "page", "id": 50_000, "table": "Customer" }),
        );
        // The empty workspace has no Customer table, so generation still
        // fails; it must fail on that and not on the ID.
        let message = response
            .error
            .map(|error| error.message)
            .unwrap_or_default();
        assert!(
            !message.contains("reserved range"),
            "50000 is the first customization ID: {message}"
        );
    }

    /// `al generate page --id -5` used to emit `page -5 "NewPage"`, and
    /// `--id 18` an object inside Microsoft's own range.
    #[test]
    fn dispatch_generate_rejects_non_positive_and_base_range_object_ids() {
        for (object_id, expected) in [
            (-5, "positive"),
            (0, "positive"),
            (18, "reserved range"),
            (49_999, "reserved range"),
        ] {
            let ws = empty_ws();
            let resp = dispatch_generate(
                &ws,
                1,
                &serde_json::json!({ "kind": "page", "id": object_id, "table": "Customer" }),
            );
            let error = resp
                .error
                .unwrap_or_else(|| panic!("id {object_id} must be rejected"));
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
            assert!(
                error.message.contains(expected),
                "id {object_id}: {}",
                error.message
            );
        }
    }

    #[test]
    fn dispatch_generate_rejects_object_id_collision() {
        let ws = empty_ws();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Page,
            id: 50100,
            name: "Existing Page".to_string(),
            ..Default::default()
        }]);

        let resp = dispatch_generate(
            &ws,
            42,
            &serde_json::json!({
                "kind": "page",
                "id": 50100,
                "name": "Demo",
                "table": "Customer"
            }),
        );

        let err = resp.error.expect("expected error response on collision");
        assert_eq!(err.code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(
            err.message.contains("50100") && err.message.contains("Existing Page"),
            "error must mention the colliding id and existing name: {}",
            err.message
        );
    }

    #[test]
    fn dispatch_generate_allows_same_id_across_kinds() {
        // BC's object-id space is per-kind; a Table 50100 must NOT block a
        // Codeunit 50100 (which is what `test` generates). Can't exercise the
        // full success path without a workspace root, but we verify the
        // collision check doesn't fire cross-kind.
        let ws = empty_ws();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 50100,
            name: "Existing Table".to_string(),
            ..Default::default()
        }]);

        let resp = dispatch_generate(
            &ws,
            43,
            &serde_json::json!({
                "kind": "test",
                "id": 50100,
                "name": "Demo"
            }),
        );

        // If the collision check fired wrongly it'd carry the "already in use"
        // string. The success / table-not-found path won't.
        if let Some(e) = resp.error {
            assert!(
                !e.message.contains("already in use"),
                "must NOT report a Codeunit/Table cross-kind collision: {}",
                e.message
            );
        }
    }

    #[test]
    fn dispatch_generate_rejects_out_of_range_object_id() {
        // i32::MAX + 1 would wrap to i32::MIN under `as i32`, performing the
        // conflict check against the wrong ID. Seed a Page at i32::MIN to
        // prove the truncated lookup is never reached.
        let ws = empty_ws();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Page,
            id: i32::MIN,
            name: "Wrapped Page".to_string(),
            ..Default::default()
        }]);

        let resp = dispatch_generate(
            &ws,
            44,
            &serde_json::json!({
                "kind": "page",
                "id": (i32::MAX as i64) + 1,
                "name": "Demo",
                "table": "Customer"
            }),
        );

        let err = resp
            .error
            .expect("expected error response for out-of-range id");
        assert_eq!(err.code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        // Must NOT be the collision message for the wrapped i32::MIN value — proving no silent truncation.
        assert!(
            !err.message.contains("Wrapped Page"),
            "out-of-range id must be rejected before the conflict check, got: {}",
            err.message
        );
    }

    #[test]
    fn dispatch_generate_defaults_object_id_when_absent() {
        let ws = empty_ws();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Page,
            id: 50100,
            name: "Default Page".to_string(),
            ..Default::default()
        }]);

        let resp = dispatch_generate(
            &ws,
            45,
            &serde_json::json!({
                "kind": "page",
                "name": "Demo",
                "table": "Customer"
            }),
        );

        let err = resp.error.expect("expected collision at default id 50100");
        assert!(
            err.message.contains("50100") && err.message.contains("Default Page"),
            "default id 50100 must be used for the conflict check: {}",
            err.message
        );
    }

    /// A project whose idRanges start at 60000, with page 60000 taken and a
    /// package Customer table to build pages on.
    fn project_in_the_60000_range() -> (tempfile::TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("app.json"),
            r#"{"id":"11111111-2222-3333-4444-555555555555","name":"Ranged","publisher":"Test","version":"1.0.0.0","idRanges":[{"from":60000,"to":60049}]}"#,
        )
        .unwrap();
        let ws = ws_rooted_at(root.path());
        ws.file_index.add_file(
            root.path().join("Taken.Page.al"),
            "page 60000 Taken\n{\n}\n".to_string(),
        );
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            fields: vec![al_symbols::FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code[20]".to_string(),
                properties: Vec::new(),
            }],
            ..Default::default()
        }]);
        (root, ws)
    }

    /// Without an `id`, the page takes the first free ID in the project's own
    /// range, not a hard-coded 50100 the compiler would reject.
    #[test]
    fn dispatch_generate_takes_the_next_free_id_in_the_project_range() {
        let (_root, ws) = project_in_the_60000_range();

        let resp = dispatch_generate(
            &ws,
            46,
            &serde_json::json!({ "kind": "page", "name": "Demo", "table": "Customer" }),
        );

        let result = resp.result.unwrap_or_else(|| panic!("{:?}", resp.error));
        let code = result["code"].as_str().unwrap();
        assert!(code.contains("page 60001"), "{code}");
        assert!(result.get("warnings").is_none(), "{result}");
    }

    #[test]
    fn dispatch_generate_warns_on_an_id_outside_the_project_range() {
        let (_root, ws) = project_in_the_60000_range();

        let resp = dispatch_generate(
            &ws,
            47,
            &serde_json::json!({ "kind": "page", "id": 50100, "name": "Demo", "table": "Customer" }),
        );

        let result = resp.result.unwrap_or_else(|| panic!("{:?}", resp.error));
        let warning = result["warnings"][0].as_str().unwrap_or_default();
        assert!(
            warning.contains("outside the idRanges") && warning.contains("60000-60049"),
            "{result}"
        );
    }

    #[test]
    fn dispatch_permissions_rejects_out_of_range_id() {
        let ws = empty_ws();
        let resp = dispatch_permissions(
            &ws,
            1,
            &serde_json::json!({
                "id": (i32::MAX as i64) + 1,
            }),
        );
        let err = resp
            .error
            .expect("expected error response for out-of-range id");
        assert_eq!(err.code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(err.message.contains("out of range"), "got: {}", err.message);
    }

    #[test]
    fn dispatch_permissions_accepts_in_range_id() {
        let ws = empty_ws();
        let resp = dispatch_permissions(
            &ws,
            2,
            &serde_json::json!({
                "id": 50123,
                "name": "Demo",
            }),
        );
        assert!(resp.error.is_none(), "got error: {:?}", resp.error);
        let content = resp
            .result
            .as_ref()
            .and_then(|v| v.get("content"))
            .and_then(|v| v.as_str())
            .expect("expected content");
        assert!(content.contains("50123"), "rendered AL: {content}");
    }

    /// A malformed source used to fail the whole request. It is now reported
    /// beside a permission set built from the files that do parse.
    #[test]
    fn dispatch_permissions_reports_a_malformed_source_and_covers_the_rest() {
        let ws = empty_ws();
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Broken.al"),
            "codeunit 50100 Broken { procedure Incomplete(".to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Good.al"),
            r#"codeunit 50101 "Good Codeunit" { procedure Run() begin end; }"#.to_string(),
        );

        let resp = dispatch_permissions(&ws, 3, &serde_json::json!({}));
        assert!(resp.error.is_none(), "got error: {:?}", resp.error);
        let result = resp.result.expect("a permission set");
        assert_eq!(result.get("objectCount").and_then(|v| v.as_u64()), Some(1));
        let content = result
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content");
        assert!(content.contains("Good Codeunit"), "rendered AL: {content}");

        let skipped = result
            .get("skipped")
            .and_then(|v| v.as_array())
            .expect("skipped list");
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0]
            .get("path")
            .and_then(|v| v.as_str())
            .is_some_and(|path| path.ends_with("Broken.al")));
    }

    #[test]
    fn new_project_missing_dir_is_invalid_params() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = ws_rooted_at(tmp.path());
        let resp = dispatch_new_project(&ws, 1, &serde_json::json!({}));
        assert_eq!(resp.error.expect("err").code, error_codes::INVALID_PARAMS);
    }

    #[test]
    fn new_project_rejects_relative_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = ws_rooted_at(tmp.path());
        let resp = dispatch_new_project(&ws, 2, &serde_json::json!({ "dir": "../evil" }));
        let err = resp.error.expect("relative dir must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("absolute"), "got: {}", err.message);
    }

    #[test]
    fn new_project_rejects_a_dir_outside_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let ws = ws_rooted_at(&root);
        let outside = tmp.path().join("elsewhere").join("MyApp");
        let resp = dispatch_new_project(
            &ws,
            5,
            &serde_json::json!({ "dir": outside.to_string_lossy() }),
        );
        let err = resp.error.expect("a dir outside the project must error");
        assert_eq!(err.code, error_codes::PATH_NOT_AUTHORIZED);
        assert!(
            err.message.contains("outside the project"),
            "got: {}",
            err.message
        );
        assert!(
            !outside.exists(),
            "nothing may be created outside the project"
        );
    }

    #[test]
    fn new_project_scaffolds_into_absolute_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = ws_rooted_at(tmp.path());
        let dir = tmp.path().join("MyApp");
        let resp = dispatch_new_project(
            &ws,
            3,
            &serde_json::json!({
                "dir": dir.to_string_lossy(),
                "name": "MyApp",
                "publisher": "Acme",
                "runtime": "16.0",
            }),
        );
        assert!(resp.error.is_none(), "scaffold failed: {:?}", resp.error);
        assert!(dir.join("app.json").exists(), "app.json must be created");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("app.json")).unwrap()).unwrap();
        assert_eq!(manifest["runtime"], "16.0");
        assert_eq!(manifest["application"], "27.0.0.0");
    }

    #[test]
    fn new_project_rejects_invalid_or_non_string_runtime() {
        for runtime in [serde_json::json!("latest"), serde_json::json!(17)] {
            let tmp = tempfile::TempDir::new().unwrap();
            let ws = ws_rooted_at(tmp.path());
            let dir = tmp.path().join("MyApp");
            let resp = dispatch_new_project(
                &ws,
                4,
                &serde_json::json!({
                    "dir": dir.to_string_lossy(),
                    "runtime": runtime,
                }),
            );
            let error = resp.error.expect("bad runtime must be rejected");
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
            assert!(!dir.exists(), "invalid request must not create a project");
        }
    }

    #[test]
    fn generate_unknown_kind_is_invalid_params() {
        let ws = empty_ws();
        let resp = dispatch_generate(&ws, 1, &serde_json::json!({ "kind": "frobnicate" }));
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("Unknown generate kind"));
    }

    /// A setting that is present and cannot be used is an error, so a client
    /// does not get another object than it asked for.
    #[test]
    fn generate_rejects_unusable_settings() {
        let ws = workspace_with_thing();
        let request = |key: &str, value: serde_json::Value| {
            let mut params = serde_json::json!({ "id": 50109, "table": "Thing" });
            params[key] = value;
            dispatch_generate(&ws, 1, &params)
        };
        for key in ["kind", "name", "table", "pageType", "subject"] {
            for (value, problem) in [
                (serde_json::json!(null), "must be a string"),
                (serde_json::json!(3), "must be a string"),
                (serde_json::json!(false), "must be a string"),
                (serde_json::json!([]), "must be a string"),
                (serde_json::json!({}), "must be a string"),
                (serde_json::json!(""), "must not be empty"),
                (serde_json::json!("  "), "must not be empty"),
            ] {
                let response = request(key, value.clone());
                let error = response
                    .error
                    .unwrap_or_else(|| panic!("{key} = {value}: {:?}", response.result));
                assert_eq!(error.code, error_codes::INVALID_PARAMS, "{key} = {value}");
                assert!(
                    error.message.contains(&format!("'{key}' {problem}")),
                    "{key} = {value}: {}",
                    error.message
                );
            }
        }
        for (key, value, message) in [
            ("kind", "pages", "Unknown generate kind: pages"),
            ("pageType", "Bogus", "Unknown page type"),
            ("table", "Nothing", "'Nothing' not found"),
            ("name", "A\nB", "line break"),
        ] {
            let error = request(key, serde_json::json!(value)).error.expect(key);
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{key}");
            assert!(error.message.contains(message), "{key}: {}", error.message);
        }
        // The page type of a report has no effect, and a wrong one still shows.
        let error = dispatch_generate(
            &ws,
            1,
            &serde_json::json!({ "kind": "report", "table": "Thing", "pageType": 7 }),
        )
        .error
        .expect("wrong type");
        assert!(error.message.contains("'pageType'"), "{}", error.message);
    }

    #[test]
    fn generate_defaults_apply_to_absent_settings() {
        let ws = workspace_with_thing();
        for (params, expected) in [
            (
                serde_json::json!({ "id": 50109, "table": "Thing" }),
                ["page 50109 \"NewPage\"", "PageType = List;"],
            ),
            (
                serde_json::json!({ "id": 50109, "table": "Thing", "kind": "page", "name": "My Card", "pageType": "Card" }),
                ["page 50109 \"My Card\"", "PageType = Card;"],
            ),
            (
                serde_json::json!({ "id": 50109, "table": "Thing", "kind": "report" }),
                ["report 50109 \"NewReport\"", "\"Thing\")"],
            ),
        ] {
            let result = dispatch_generate(&ws, 1, &params).result.expect("code");
            let code = result["code"].as_str().unwrap();
            for text in expected {
                assert!(code.contains(text), "{params}: {code}");
            }
        }
    }

    fn workspace_with_thing() -> Workspace {
        let ws = empty_ws();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/src/Thing.Table.al"),
            "table 50100 Thing\n{\n    fields { field(1; ID; Integer) { } }\n}\n".to_string(),
        );
        ws
    }

    #[test]
    fn generate_page_missing_table_reports_table_not_found() {
        let ws = empty_ws();
        let resp = dispatch_generate(
            &ws,
            2,
            &serde_json::json!({ "kind": "page", "name": "P", "table": "NoSuchTable" }),
        );
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("NoSuchTable"));
    }

    #[test]
    fn generate_page_scaffolds_workspace_table_with_fields() {
        let ws = empty_ws();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/src/TestCustomer.Table.al"),
            r#"table 50100 "Test Customer"
{
    fields
    {
        field(1; "No."; Code[20])
        {
        }
        field(2; Name; Text[100])
        {
        }
    }
}
"#
            .to_string(),
        );
        let resp = dispatch_generate(
            &ws,
            3,
            &serde_json::json!({
                "kind": "page", "name": "Test Customer Card",
                "table": "Test Customer", "id": 50150
            }),
        );
        assert!(
            resp.error.is_none(),
            "workspace table must be found: {:?}",
            resp.error
        );
        let code = resp.result.expect("result")["code"]
            .as_str()
            .expect("code string")
            .to_string();
        assert!(
            code.contains("Test Customer"),
            "page must reference the source table: {code}"
        );
        assert!(
            code.contains("No.") && code.contains("Name"),
            "page must scaffold the table's field controls: {code}"
        );
    }

    #[test]
    fn generate_test_with_subject_codeunit_emits_test_stubs() {
        let ws = empty_ws();
        ws.file_index.add_file(
            std::path::PathBuf::from("/proj/src/SalesMgt.Codeunit.al"),
            r#"codeunit 50100 "Sales Mgt"
{
    procedure PostSale()
    begin
    end;

    local procedure InternalHelper()
    begin
    end;

    procedure CancelSale()
    begin
    end;
}
"#
            .to_string(),
        );
        let resp = dispatch_generate(
            &ws,
            10,
            &serde_json::json!({
                "kind": "test",
                "name": "Sales Mgt Tests",
                "subject": "Sales Mgt",
                "id": 50200
            }),
        );
        assert!(
            resp.error.is_none(),
            "subject codeunit must be found: {:?}",
            resp.error
        );
        let code = resp.result.expect("result")["code"]
            .as_str()
            .expect("code string")
            .to_string();
        assert!(!code.trim().is_empty(), "generated test must be non-empty");
        assert!(
            code.contains("Subtype = Test;"),
            "generated codeunit must be a Test subtype: {code}"
        );
        assert!(
            code.contains("[Test]"),
            "generated test must contain [Test] attributes from the subject's methods: {code}"
        );
        // Public methods become stubs; the local one must be filtered out.
        assert!(
            code.contains("TestPostSale") && code.contains("TestCancelSale"),
            "each public subject method must get a stub: {code}"
        );
        assert!(
            !code.contains("InternalHelper"),
            "local subject methods must not produce stubs: {code}"
        );
    }

    #[test]
    fn generate_test_with_unknown_subject_is_invalid_params() {
        let ws = empty_ws();
        let resp = dispatch_generate(
            &ws,
            11,
            &serde_json::json!({
                "kind": "test",
                "name": "T",
                "subject": "No Such Codeunit",
                "id": 50201
            }),
        );
        let err = resp.error.expect("missing subject must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(
            err.message.contains("No Such Codeunit"),
            "error must name the missing subject: {}",
            err.message
        );
    }

    #[test]
    fn generate_test_without_subject_is_invalid_params() {
        let ws = empty_ws();
        let resp = dispatch_generate(
            &ws,
            12,
            &serde_json::json!({ "kind": "test", "name": "Empty Tests", "id": 50202 }),
        );
        let error = resp.error.expect("missing subject must fail");
        assert_eq!(error.code, error_codes::INVALID_PARAMS);
        assert!(error.message.contains("requires a subject"));
    }

    #[test]
    fn permissions_xml_format_returns_xml_content_and_count() {
        let ws = empty_ws();
        let resp = dispatch_permissions(
            &ws,
            1,
            &serde_json::json!({ "format": "xml", "roleId": "TESTROLE", "name": "Demo" }),
        );
        assert!(resp.error.is_none(), "got error: {:?}", resp.error);
        let r = resp.result.expect("result");
        assert_eq!(r.get("format").and_then(|v| v.as_str()), Some("xml"));
        assert!(
            r.get("objectCount").and_then(|v| v.as_u64()).is_some(),
            "xml branch must expose objectCount"
        );
        let content = r.get("content").and_then(|v| v.as_str()).expect("content");
        assert!(
            content.contains('<'),
            "xml branch must render XML, got: {content}"
        );
    }

    #[test]
    fn permissions_rejects_unknown_format() {
        let ws = empty_ws();
        let resp = dispatch_permissions(&ws, 2, &serde_json::json!({ "format": "totally-bogus" }));
        let error = resp.error.expect("unknown format must be rejected");
        assert_eq!(error.code, error_codes::INVALID_PARAMS);
        assert!(resp.result.is_none());
    }
}
