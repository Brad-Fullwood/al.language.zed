//! Debug session dispatcher.

use al_protocol::jsonrpc::{Response, RpcError};
use al_workspace::Workspace;
use serde::Serialize;

use super::serialized_response;

/// Serialize each item of `items` into a JSON array, returning an
/// `INTERNAL_ERROR` `Response` (as `Err`) if any element fails. This surfaces
/// serialization failures instead of silently dropping items
/// (`filter_map(...ok())`) or emitting empty objects (`unwrap_or_default()`).
// Err is a ready-to-send JSON-RPC `Response` (cold path); boxing it would only
// scatter `*` derefs across callers.
#[allow(clippy::result_large_err)]
fn serialize_each<T: Serialize>(
    id: u64,
    items: impl IntoIterator<Item = T>,
    cmd: &str,
) -> Result<Vec<serde_json::Value>, Response> {
    items
        .into_iter()
        .map(|item| serde_json::to_value(&item))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            tracing::error!(cmd, error = %e, "serialization failed for debug item");
            Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: al_protocol::jsonrpc::error_codes::INTERNAL_ERROR,
                    message: format!("serialization failed for {cmd}: {e}"),
                }),
                ..Default::default()
            }
        })
}

fn no_session(id: u64) -> Response {
    Response::error(
        id,
        al_protocol::jsonrpc::error_codes::INTERNAL_ERROR,
        "No active debug session",
    )
}

/// Runs the tenant guard on a cloud session before a follow-up reaches it.
/// `start` checks the tenant once, but a later request can name another
/// tenant, so each follow-up checks the session's own tenant again. The
/// purpose that passed at `start` is kept in the session's configuration
/// (see [`keep_declared_purpose`]) and counts when the follow-up types none.
fn guard_retained(config: &al_dap::dap::bc_debug::BcDebugConfig) -> Result<(), String> {
    if config.environment_type.eq_ignore_ascii_case("OnPrem") {
        return Ok(());
    }
    al_bc::tenant_guard::guard_kept_connection(
        Some(&config.tenant),
        config.tenant_purpose.as_deref(),
    )
    .map(|_| ())
    .map_err(|refusal| {
        format!(
            "{} This debug session is on tenant {}.",
            refusal.0, config.tenant
        )
    })
}

/// The configuration a started session keeps: the purpose typed with the
/// `start` request, which passed the guard, replaces the launch
/// configuration's. Later requests on the session fall back to it.
fn keep_declared_purpose(
    mut config: al_dap::dap::bc_debug::BcDebugConfig,
) -> al_dap::dap::bc_debug::BcDebugConfig {
    if let Some(purpose) = al_bc::tenant_guard::declared_purpose() {
        config.tenant_purpose = Some(purpose);
    }
    config
}

fn missing_cmd(id: u64, msg: &str) -> Response {
    Response::error(id, al_protocol::jsonrpc::error_codes::INVALID_PARAMS, msg)
}

fn optional_non_empty_string<'a>(
    params: &'a serde_json::Value,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => {
            let value = value
                .as_str()
                .ok_or_else(|| format!("'{key}' must be a string when supplied"))?
                .trim();
            if value.is_empty() {
                Err(format!("'{key}' must not be empty"))
            } else {
                Ok(Some(value))
            }
        }
    }
}

fn optional_frame_id(params: &serde_json::Value) -> Result<i64, String> {
    match params.get("frameId") {
        None => Ok(0),
        Some(value) => value
            .as_i64()
            .ok_or_else(|| "'frameId' must be an integer when supplied".to_string()),
    }
}

fn optional_i32_param(params: &serde_json::Value, key: &str) -> Result<Option<i32>, String> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => {
            let value = value
                .as_i64()
                .ok_or_else(|| format!("'{key}' must be an integer when supplied"))?;
            i32::try_from(value)
                .map(Some)
                .map_err(|_| format!("'{key}' is outside the supported i32 range"))
        }
    }
}

/// The object a breakpoint on 1-based `line` of `path` belongs to, by the
/// rule the native debug adapter uses as well
/// ([`crate::server::dap_mode::object_at_line`]).
pub(in crate::server::daemon) fn object_at_line(
    workspace: &Workspace,
    path: &std::path::Path,
    line: u32,
) -> Option<al_source::file_index::CachedObjectInfo> {
    crate::server::dap_mode::object_at_line(&workspace.file_index, path, line)
}

/// Resolve `(objectType, objectId)` from the workspace file index for the
/// object around 1-based `line` of a file, so daemon breakpoints land at the
/// correct BC object instead of `(0, 0)`. Returns `None` when the file isn't
/// indexed yet — the caller must then either supply the metadata explicitly
/// or surface an error.
fn resolve_object_metadata(
    workspace: &Workspace,
    file: &str,
    line: u32,
) -> Option<(i32, i32, i64)> {
    use al_dap::dap::native_dap::kind_to_object_type;
    // The CLI sends `file` as a `file://` URI (via `file_to_uri`); internal
    // callers may pass a plain filesystem path. The file index is keyed by
    // plain paths, so `PathBuf::from("file:///…")` never matched and every
    // CLI breakpoint failed with "file is not indexed". Accept both forms.
    let path = url::Url::parse(file)
        .ok()
        .filter(|u| u.scheme() == "file")
        .and_then(|u| u.to_file_path().ok())
        .unwrap_or_else(|| std::path::PathBuf::from(file));
    let info = object_at_line(workspace, &path, line)?;
    // BC object IDs are i32; reject (return None) rather than silently wrap an
    // out-of-range cached i64 so breakpoints never land on the wrong object.
    let id = i32::try_from(info.id?).ok()?;
    let line_shift =
        crate::server::dap_mode::debugger_line_shift(&workspace.file_index, &path, &info);
    Some((kind_to_object_type(&info.kind), id, line_shift))
}

/// The line shift of each BC object from the workspace file index, the lookup
/// the editor adapter makes for its stack frames (`native_dap_object_source`).
fn line_shift_resolver(workspace: &Workspace) -> al_dap::native_debug::LineShiftResolver {
    let file_index = std::sync::Arc::clone(&workspace.file_index);
    Box::new(move |object_type, object_id| {
        crate::server::dap_mode::native_dap_object_source(&file_index, object_type, object_id)
            .map_or(0, |source| source.line_shift)
    })
}

pub(super) use al_bc::launch::pick_config as pick_named_config;

/// The active project's root, waiting a moment for a writer.
///
/// A manifest refresh holds the project write lock for a moment. These sync
/// callers used one `try_read`, so a request that overlapped a refresh was
/// told there was no active project. Two of them are called from
/// `build_dispatch`, so they stay sync. Inside a tokio runtime the wait is
/// [`super::project_root_with_wait`], which sleeps no runtime thread. Outside
/// one it retries for up to about 50 ms.
fn project_root(workspace: &Workspace) -> Option<std::path::PathBuf> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return super::project_root_with_wait(workspace).ok().flatten();
    }
    for _ in 0..50 {
        if let Ok(guard) = workspace.project.try_read() {
            return guard.as_ref().map(|project| project.root.clone());
        }
        std::thread::yield_now();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    None
}

pub(super) fn resolve_debug_config(
    workspace: &Workspace,
    params: &serde_json::Value,
) -> Result<al_dap::dap::bc_debug::BcDebugConfig, String> {
    resolve_server_config(workspace, params).map(|picked| debug_config_from_server_config(&picked))
}

/// The entry of the project's launch file that `params.config` names, or the
/// first one.
fn resolve_server_config(
    workspace: &Workspace,
    params: &serde_json::Value,
) -> Result<al_bc::launch::BcServerConfig, String> {
    use al_bc::launch::find_launch_config;

    let project_root = project_root(workspace).ok_or_else(|| "No active project".to_string())?;

    let debug_file = find_launch_config(&project_root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            "No debug configuration found in project (.zed/debug.json or .vscode/launch.json)"
                .to_string()
        })?;

    let config_name = optional_non_empty_string(params, "config")?;
    pick_named_config(&debug_file.configs, config_name).cloned()
}

pub(super) fn debug_config_from_server_config(
    bc_cfg: &al_bc::launch::BcServerConfig,
) -> al_dap::dap::bc_debug::BcDebugConfig {
    use al_bc::launch::{AuthMethod, EnvironmentType};
    use al_dap::dap::bc_debug::BcDebugConfig;

    let mut config = BcDebugConfig::from_dap_args(&bc_cfg.debug_args);
    config.server = bc_cfg.server.clone();
    config.server_instance = bc_cfg.server_instance.clone();
    if let Some(port) = bc_cfg.port {
        config.port = port;
    }
    if let Some(tenant) = &bc_cfg.tenant {
        config.tenant = tenant.clone();
    }
    config.environment_type = match bc_cfg.environment_type {
        EnvironmentType::OnPrem => "OnPrem".to_string(),
        EnvironmentType::Sandbox => "Sandbox".to_string(),
        EnvironmentType::Production => "Production".to_string(),
    };
    config.environment_name = bc_cfg.environment_name.clone();
    if bc_cfg.debug_args.get("authentication").is_none() {
        config.authentication = match bc_cfg.authentication {
            AuthMethod::Windows => "Windows".to_string(),
            AuthMethod::UserPassword => "UserPassword".to_string(),
            AuthMethod::AAD => "AAD".to_string(),
        };
    }
    if bc_cfg.debug_args.get("validateServerCertificate").is_none()
        && bc_cfg.debug_args.get("acceptInvalidCerts").is_none()
    {
        config.accept_invalid_certs = bc_cfg.accept_invalid_certs;
    }
    config
}

pub(super) fn debug_uses_oauth(config: &al_dap::dap::bc_debug::BcDebugConfig) -> bool {
    !config.environment_type.eq_ignore_ascii_case("OnPrem")
        || config.authentication.eq_ignore_ascii_case("AAD")
        || config
            .authentication
            .eq_ignore_ascii_case("MicrosoftEntraID")
}

fn has_inline_debug_config(params: &serde_json::Value) -> bool {
    // `server` identifies an on-prem target; `tenant` / `environmentName`
    // identify a BC online target. Do not require a meaningless `server`
    // placeholder merely to select the inline cloud configuration path.
    ["server", "tenant", "environmentName"]
        .iter()
        .any(|field| params.get(field).is_some())
}

/// Where the daemon may spend the user's cached Business Central credential
/// for this request, and whether TLS verification may be turned off.
///
/// One rule, applied to every debug configuration regardless of where it came
/// from: `al_project::trust::authorize_cached_credential`. Both the inline
/// configuration an MCP caller passes and the named one that comes out of the
/// repository's own launch file go through it, because both are written by
/// someone other than the person whose token it is.
pub(super) fn authorize_debug_target(
    workspace: &Workspace,
    config: &al_dap::dap::bc_debug::BcDebugConfig,
    source: al_project::trust::TargetSource,
) -> Result<al_project::trust::CredentialAuthorization, String> {
    let Some(project_root) = project_root(workspace) else {
        return Err(
            "No active project, so no Business Central target can be authorised".to_string(),
        );
    };
    let target = debug_target(config);
    al_project::trust::authorize_cached_credential(
        &project_root,
        &target,
        al_project::trust::CredentialKind::Bearer,
        source,
    )
}

fn debug_target(config: &al_dap::dap::bc_debug::BcDebugConfig) -> al_project::trust::BcTarget {
    al_project::trust::BcTarget::from_debug(
        &config.environment_type,
        config.server.as_deref(),
        config.port,
    )
    .with_tenant(Some(&config.tenant), config.tenant_purpose.as_deref())
}

/// The same decision for a launch configuration used outside the debugger:
/// symbol download from a BC server, and publish.
pub(in crate::server) fn authorize_launch_target(
    workspace: &Workspace,
    config: &al_bc::launch::BcServerConfig,
) -> Result<al_project::trust::CredentialAuthorization, String> {
    let Some(project_root) = project_root(workspace) else {
        return Err(
            "No active project, so no Business Central target can be authorised".to_string(),
        );
    };
    let kind = match config.authentication {
        al_bc::launch::AuthMethod::AAD => al_project::trust::CredentialKind::Bearer,
        _ => al_project::trust::CredentialKind::Basic,
    };
    al_project::trust::authorize_cached_credential(
        &project_root,
        &al_project::trust::BcTarget::from_launch(config),
        kind,
        al_project::trust::TargetSource::Repository,
    )
}

/// Authorise a live Business Central test run against the launch
/// configuration it picked, and keep `acceptInvalidCerts` only where the
/// authorisation grants it.
///
/// The test runner sends `BC_ACCESS_TOKEN`, or `BC_USERNAME` and `BC_PASSWORD`,
/// from the environment. The environment is the user's, but the server comes
/// from a launch file the repository carries, which is the case `publish` is
/// authorised for. Nothing calls this yet: `tests.run*` and the Run Test code
/// lens report live tests as skipped until a TestRunnerHub client exists, and
/// that client calls this before it connects.
#[allow(dead_code)]
pub(crate) fn authorize_live_test_target(
    project_root: &std::path::Path,
    config: &mut al_bc::launch::BcServerConfig,
) -> Result<(), String> {
    let authorization = al_project::trust::authorize_cached_credential(
        project_root,
        &al_project::trust::BcTarget::from_launch(config),
        al_project::trust::CredentialKind::Environment,
        al_project::trust::TargetSource::Repository,
    )?;
    config.accept_invalid_certs &= authorization.may_accept_invalid_certs;
    Ok(())
}

/// The bearer token a debug configuration authenticates with, and the
/// authorisation that decides whether it may be spent on that target.
///
/// Both halves live here so a caller cannot have one without the other.
/// `tests.snapshot_capture` repeated the acquire sequence
/// (`debug_uses_oauth` -> `access_token_from_env` -> `acquire_token`) and left
/// the authorisation out, which handed the user's cached token to whatever
/// server a cloned repository's launch file named.
///
/// A caller that brings its own token in `supplied` spends its own credential,
/// so only the cached paths are authorised. `accept_invalid_certs` is checked
/// either way, because turning off TLS verification is the target's decision
/// rather than the token's.
///
/// `Err` carries the JSON-RPC code the dispatcher should answer with.
pub(super) async fn acquire_bc_token(
    workspace: &Workspace,
    config: &al_dap::dap::bc_debug::BcDebugConfig,
    supplied: &str,
    source: al_project::trust::TargetSource,
) -> Result<String, (i32, String)> {
    use al_protocol::jsonrpc::error_codes;

    // A caller-supplied token reaches the same tenant, so the guard does not
    // wait for the credential authorisation below.
    if !config.environment_type.eq_ignore_ascii_case("OnPrem") {
        al_bc::tenant_guard::guard_cloud_connection(
            Some(&config.tenant),
            config.tenant_purpose.as_deref(),
        )
        .map_err(|refusal| (error_codes::INVALID_PARAMS, refusal.0))?;
        // A token the request carries gets the tenant check a token from the
        // environment gets in access_token_for_tenant.
        if !supplied.is_empty() {
            al_bc::http_auth::check_token_tenant(supplied, &config.tenant)
                .map_err(|error| (error_codes::INVALID_PARAMS, error.to_string()))?;
        }
    }
    let spends_cached_credential = supplied.is_empty() && debug_uses_oauth(config);
    if spends_cached_credential || config.accept_invalid_certs {
        let authorization = authorize_debug_target(workspace, config, source)
            .map_err(|message| (error_codes::INVALID_PARAMS, message))?;
        if config.accept_invalid_certs && !authorization.may_accept_invalid_certs {
            return Err((
                error_codes::INVALID_PARAMS,
                "Refusing to disable TLS verification for this target: set acceptInvalidCerts in \
                 the project's own debug configuration, trust the project, and pass 'config'."
                    .to_string(),
            ));
        }
    }
    // The cached path reaches the same check through authorize_debug_target above.
    if !supplied.is_empty() && config.environment_type.eq_ignore_ascii_case("OnPrem") {
        al_project::trust::check_transport(
            &debug_target(config),
            al_project::trust::CredentialKind::Bearer,
        )
        .map_err(|message| (error_codes::INVALID_PARAMS, message))?;
    }
    if !spends_cached_credential {
        return Ok(supplied.to_string());
    }

    // MCP/CLI callers normally authenticate through the shared OAuth cache
    // (`authenticate login`). Requiring them to extract that bearer token and
    // pass it back defeats the purpose of the cache and made the first real MCP
    // call negotiate with an empty bearer token.
    match al_bc::http_auth::access_token_for_tenant(Some(&config.tenant)) {
        Ok(Some(token)) => Ok(token),
        Ok(None) => {
            // A daemon request that carried no access token (none at all, or
            // only a username and password) has nobody to answer
            // a browser or device code prompt: it waited out the CLI's 30 s
            // deadline. Standard route checked: the OAuth cache
            // with Auto sign-in. It is kept for the cached token and its
            // refresh, and sign-in is switched off for this case.
            let sign_in = if al_bc::http_auth::daemon_request_lacks_access_token() {
                al_symbols::oauth::SignInMode::CachedOnly
            } else {
                al_symbols::oauth::SignInMode::Auto
            };
            let client = reqwest::Client::new();
            let settings = workspace
                .project
                .read()
                .await
                .as_ref()
                .map_or_else(
                    || Ok(Default::default()),
                    |p| {
                        al_symbols::oauth::AuthSettings::for_tenant(
                            Some(&p.root),
                            &p.server_configs,
                            &config.tenant,
                        )
                    },
                )
                .map_err(|error| {
                    (
                        error_codes::INVALID_PARAMS,
                        format!("Invalid entraIdAuthentication: {error}"),
                    )
                })?;
            al_symbols::oauth::acquire_token_with_settings(
                &client,
                &config.tenant,
                &settings,
                sign_in,
                |message| {
                    // The text goes to the user. It can hold a sign-in code or
                    // the Entra error, so the log only records that it was shown.
                    tracing::info!("Business Central authentication message shown to the user");
                    al_symbols::oauth::announce(message);
                },
            )
            .await
            .map_err(token_failure)
        }
        Err(error) => Err((
            error_codes::INVALID_PARAMS,
            format!("Invalid bearer-token environment: {error}"),
        )),
    }
}

/// The answer for a failed token request. Only "no cached sign-in" becomes
/// MissingCredentials, which tells the caller to pass credentials. A failed
/// refresh or a configuration error keeps its own text.
fn token_failure(error: al_symbols::oauth::OAuthError) -> (i32, String) {
    use al_protocol::jsonrpc::error_codes;
    match error {
        al_symbols::oauth::OAuthError::SignInRequired => (
            error_codes::INVALID_PARAMS,
            al_bc::bc_client::BcClientError::MissingCredentials.to_string(),
        ),
        error => (
            error_codes::INTERNAL_ERROR,
            format!("Business Central authentication failed: {error}"),
        ),
    }
}

async fn debug_start(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_dap::dap::bc_debug::BcDebugConfig;
    use al_dap::native_debug::NativeDebugSession;
    use al_protocol::jsonrpc::error_codes;

    let supplied_access_token = match params.get("accessToken") {
        None => String::new(),
        Some(value) => match value.as_str() {
            Some(token) => token.to_string(),
            None => {
                return Response::error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'accessToken' must be a string when supplied",
                );
            }
        },
    };
    if let Err(message) = optional_non_empty_string(params, "config") {
        return Response::error(id, error_codes::INVALID_PARAMS, message);
    }
    if let Some(field) = refused_start_field(params) {
        return Response::error(
            id,
            error_codes::INVALID_PARAMS,
            format!(
                "'{field}' is not supported by `debug start`: the session always waits for the next Web client session. An attach through `al-lsp --dap` uses it"
            ),
        );
    }

    // Look up the named config in the project's debug configuration.
    // or fall back to parsing full DAP args from params for backward compat.
    let inline = params.get("config").is_none() && has_inline_debug_config(params);
    let resolved = if inline {
        check_start_mode(params).map(|()| BcDebugConfig::from_dap_args(params))
    } else {
        resolve_server_config(workspace, params).and_then(|picked| {
            check_start_mode(&picked.debug_args)
                .map_err(|reason| format!("Debug config {:?}: {reason}", picked.name))?;
            Ok(debug_config_from_server_config(&picked))
        })
    };
    let config = match resolved {
        Ok(config) => config,
        Err(message) => return Response::error(id, error_codes::INVALID_PARAMS, message),
    };
    if let Err(message) = config.validate_native() {
        return Response::error(id, error_codes::INVALID_PARAMS, message);
    }
    {
        // A `start` declared for another tenant must not stop the retained
        // session, so it is refused before any request is sent.
        let slot = workspace.debug_session.lock().await;
        if let Some(session) = slot.as_ref() {
            if let Err(message) = guard_retained(&session.config) {
                return Response::error(id, error_codes::INVALID_PARAMS, message);
            }
        }
    }

    let source = if inline {
        al_project::trust::TargetSource::Inline
    } else {
        al_project::trust::TargetSource::Repository
    };
    let access_token =
        match acquire_bc_token(workspace, &config, &supplied_access_token, source).await {
            Ok(token) => token,
            Err((code, message)) => return Response::error(id, code, message),
        };
    let config = keep_declared_purpose(config);

    let onprem_web_base =
        if config.launch_browser && config.environment_type.eq_ignore_ascii_case("OnPrem") {
            if config.accept_invalid_certs {
                al_bc::http_auth::warn_insecure_tls("debug web endpoint");
            }
            let http = match web_endpoint_client(config.accept_invalid_certs) {
                Ok(client) => client,
                Err(error) => {
                    return Response::error(
                        id,
                        error_codes::INTERNAL_ERROR,
                        format!("Cannot create the debug HTTP client: {error}"),
                    );
                }
            };
            match al_dap::dap::bc_debug::get_web_endpoint(&http, &config, &access_token).await {
                Ok(endpoint) => Some(endpoint),
                Err(error) => {
                    return Response::error(
                        id,
                        error_codes::INTERNAL_ERROR,
                        format!("Cannot resolve the on-premises Web client URL: {error}"),
                    );
                }
            }
        } else {
            None
        };
    let launch_browser = config.launch_browser;

    match NativeDebugSession::start_resolving(config, &access_token, line_shift_resolver(workspace))
        .await
    {
        Ok(mut session) => {
            let session_id = session.session_id().to_string();
            let browser_url = if launch_browser {
                match al_dap::dap::native_dap::build_debug_browser_url_with_affinity(
                    &session.config,
                    &session_id,
                    session.session.affinity_cookie.as_deref(),
                    onprem_web_base.as_deref(),
                ) {
                    Ok(url) => Some(url),
                    Err(error) => {
                        // The session is attached in
                        // Business Central and has no Drop, so dropping it
                        // here left the debugger attached.
                        if let Err(stop_error) = session.stop().await {
                            tracing::warn!(
                                stop_error = %stop_error.log_text(),
                                "debug start: stopping the unused session failed"
                            );
                        }
                        return Response::error(
                            id,
                            error_codes::INTERNAL_ERROR,
                            format!("Cannot build the Web client URL: {error}"),
                        );
                    }
                }
            } else {
                None
            };
            abort_bind_pump(&workspace.debug_session);
            let mut slot = workspace.debug_session.lock().await;
            // Another `start` can fill the slot while this one connects, so
            // the check runs again here.
            let retained_guard = match slot.as_ref() {
                Some(old_session) => guard_retained(&old_session.config),
                None => Ok(()),
            };
            if let Err(message) = retained_guard {
                let retained_id = slot.as_ref().map(|old| old.session_id().to_string());
                drop(slot);
                if let Some(retained_id) = retained_id {
                    spawn_bind_pump(workspace.debug_session.clone(), retained_id);
                }
                if let Err(stop_error) = session.stop().await {
                    tracing::warn!(
                        stop_error = %stop_error.log_text(),
                        "debug start: stopping the unused session failed"
                    );
                }
                return Response::error(id, error_codes::INVALID_PARAMS, message);
            }
            // Replacing the stored session without a stop
            // left the old one attached in Business Central.
            if let Some(mut old) = slot.take() {
                if let Err(stop_error) = old.stop().await {
                    tracing::warn!(
                        stop_error = %stop_error.log_text(),
                        "debug start: stopping the previous session failed"
                    );
                }
            }
            *slot = Some(session);
            drop(slot);
            spawn_bind_pump(workspace.debug_session.clone(), session_id.clone());
            Response {
                id,
                result: Some(serde_json::json!({
                    "cmd": "start",
                    "status": "running",
                    "session": session_id,
                    "browserUrl": browser_url,
                })),
                error: None,
                ..Default::default()
            }
        }
        Err(e) => Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INTERNAL_ERROR,
                message: format!("Debug start failed: {e}"),
            }),
            ..Default::default()
        },
    }
}

/// The client for the on-premises web endpoint lookup. The request carries
/// the token, so a redirect is returned as the answer instead of followed to
/// another host.
fn web_endpoint_client(accept_invalid_certs: bool) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(300))
        .danger_accept_invalid_certs(accept_invalid_certs)
        .build()
}

type DebugSlot =
    std::sync::Arc<tokio::sync::Mutex<Option<al_dap::native_debug::NativeDebugSession>>>;

/// The running bind pump of each session slot, keyed by the slot's address.
/// A pump holds a clone of its slot, so the address is not reused while the
/// pump runs.
static BIND_PUMPS: std::sync::Mutex<Vec<(usize, tokio::task::AbortHandle)>> =
    std::sync::Mutex::new(Vec::new());

fn slot_key(slot: &DebugSlot) -> usize {
    std::sync::Arc::as_ptr(slot) as usize
}

/// Stop the bind pump of `slot`. The pump can hold the slot while it waits on
/// Business Central for configurationDone, so stop, shutdown and a new
/// `start` end it before they take the slot. Ending it drops its wait, and a
/// late answer to that call is skipped by its invocation id.
fn abort_bind_pump(slot: &DebugSlot) {
    let key = slot_key(slot);
    let mut pumps = BIND_PUMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pumps.retain(|(pump_key, handle)| {
        if *pump_key == key {
            handle.abort();
            false
        } else {
            !handle.is_finished()
        }
    });
}

/// Poll the session every 100 ms until BC's bind callback has been handled.
/// The DAP adapter does the same from its event forwarder
/// (`native_dap/events.rs`). The task ends when the session is stopped or
/// replaced, or when [`abort_bind_pump`] ends it. A tick that finds the slot
/// in use is skipped.
fn spawn_bind_pump(slot: DebugSlot, session_id: String) {
    abort_bind_pump(&slot);
    let key = slot_key(&slot);
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let Ok(mut guard) = slot.try_lock() else {
                continue;
            };
            let Some(session) = guard.as_mut() else {
                return;
            };
            if session.session_id() != session_id || session.bind_pending().await {
                return;
            }
        }
    });
    BIND_PUMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((key, task.abort_handle()));
}

/// The `debug start` fields this daemon does not act on. The native session
/// always waits for the next Web client session, so a request that names a
/// session or another client is refused instead of ignored.
fn refused_start_field(params: &serde_json::Value) -> Option<&'static str> {
    ["breakOnNext", "sessionId"]
        .into_iter()
        .find(|field| params.get(*field).is_some())
}

/// Refuse a configuration that asks for another kind of session than the one
/// `debug start` opens, and name the debug adapter request that runs it. A
/// launch that names a client or a session also needs the attach request,
/// because an adapter launch does not read those fields either.
fn check_start_mode(config: &serde_json::Value) -> Result<(), String> {
    use al_dap::dap::request_mode::{request_mode, requested_command, RequestMode};

    let (wanted, request) = match request_mode(requested_command(config)?, config)? {
        RequestMode::Attach => ("an attach".to_string(), "attach"),
        RequestMode::Capture => ("a snapshot capture".to_string(), "attach"),
        RequestMode::Replay => ("a snapshot replay".to_string(), "launch"),
        RequestMode::Launch => {
            let parsed = al_dap::dap::bc_debug::BcDebugConfig::from_dap_args(config);
            if let Some(session) = parsed.session_id {
                (format!("session {session}"), "attach")
            } else if let Some(client) = parsed
                .break_on_next
                .filter(|client| !client.eq_ignore_ascii_case("WebClient"))
            {
                (format!("a {client} session"), "attach")
            } else {
                return Ok(());
            }
        }
    };
    Err(format!(
        "it asks for {wanted}, and `debug start` only runs a launch that waits for the next Web \
         client session. Start it from the editor's debug panel or through `al-lsp --dap`, with \
         `request` set to `{request}`"
    ))
}

async fn debug_breakpoint(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let file = match optional_non_empty_string(params, "file") {
        Ok(Some(file)) => file.to_string(),
        Ok(None) => {
            return Response::error(id, error_codes::INVALID_PARAMS, "Missing 'file' parameter");
        }
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    // Reject missing/overflowing `line` rather than silently defaulting
    // to line 0 — a client bug that omits the field would otherwise
    // create a phantom breakpoint at the top of the file.
    let Some(line) = params
        .get("line")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|line| *line > 0)
    else {
        return Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INVALID_PARAMS,
                message: "Missing or out-of-range 'line' parameter (must be 1..=u32::MAX)"
                    .to_string(),
            }),
            ..Default::default()
        };
    };
    let condition = match optional_non_empty_string(params, "condition") {
        Ok(condition) => condition.map(str::to_string),
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };

    // Prefer caller-supplied objectType/objectId; otherwise
    // resolve from the workspace file_index. Defaulting to (0, 0)
    // routes the breakpoint at the wrong object — BC accepts the
    // request but never hits the line.
    //
    // `as i32` would silently wrap an out-of-range value; `try_from`
    // rejects it so an upstream caller bug surfaces instead of
    // silently routing at the wrong object.
    let resolved = resolve_object_metadata(workspace, &file, line);
    let explicit_type = match optional_i32_param(params, "objectType") {
        Ok(value) => value,
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    let explicit_id = match optional_i32_param(params, "objectId") {
        Ok(value) => value,
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    if explicit_type.is_some() != explicit_id.is_some() {
        return Response::error(
            id,
            error_codes::INVALID_PARAMS,
            "'objectType' and 'objectId' must be supplied together",
        );
    }
    let obj_type = explicit_type.or(resolved.map(|(object_type, _, _)| object_type));
    let obj_id = explicit_id.or(resolved.map(|(_, object_id, _)| object_id));

    // An explicit objectType/objectId names an object the index did not look up,
    // so no shift is known for it.
    let line_shift = if explicit_type.is_some() {
        0
    } else {
        resolved.map_or(0, |(_, _, shift)| shift)
    };
    let (obj_type, obj_id) = match (obj_type, obj_id) {
        (Some(t), Some(i)) => (t, i),
        _ => {
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INVALID_PARAMS,
                    message: format!(
                        "Cannot resolve object metadata for breakpoint in {file:?} — \
                             file is not indexed and caller did not supply \
                             objectType/objectId"
                    ),
                }),
                ..Default::default()
            };
        }
    };

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => {
            let bps: Vec<(u32, Option<&str>)> = vec![(line, condition.as_deref())];
            match session
                .set_breakpoints(&file, &bps, obj_type, obj_id, line_shift)
                .await
            {
                Ok(verified) => match serialize_each(id, verified, "breakpoint") {
                    Ok(bp_json) => Response {
                        id,
                        result: Some(serde_json::json!({
                            "cmd": "breakpoint",
                            "breakpoints": bp_json,
                        })),
                        error: None,
                        ..Default::default()
                    },
                    Err(err_response) => err_response,
                },
                Err(e) => Response {
                    id,
                    result: None,
                    error: Some(RpcError {
                        code: error_codes::INTERNAL_ERROR,
                        message: format!("set_breakpoints failed: {e}"),
                    }),
                    ..Default::default()
                },
            }
        }
    }
}

async fn debug_state(workspace: &Workspace, id: u64, _params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.state().await {
            Ok(state) => {
                /// The state with the queued breakpoints Business Central
                /// refused at the bind, each reported once.
                #[derive(Serialize)]
                struct StateReply {
                    #[serde(flatten)]
                    state: al_dap::dap::types::DebugState,
                    #[serde(skip_serializing_if = "Vec::is_empty")]
                    warnings: Vec<String>,
                }
                let reply = StateReply {
                    state,
                    warnings: session.take_bind_warnings(),
                };
                serialized_response(id, &reply, "state")
            }
            Err(e) => Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!("state() failed: {e}"),
                }),
                ..Default::default()
            },
        },
    }
}

async fn debug_stack(workspace: &Workspace, id: u64, _params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.stack().await {
            Ok(frames) => Response {
                id,
                result: Some(serde_json::json!({
                    "cmd": "stack",
                    "frames": frames,
                })),
                error: None,
                ..Default::default()
            },
            Err(e) => Response::error(
                id,
                error_codes::INTERNAL_ERROR,
                format!("stack() failed: {e}"),
            ),
        },
    }
}

async fn debug_variables(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
    cmd: &str,
) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let frame_id = match optional_frame_id(params) {
        Ok(frame_id) => frame_id,
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => {
            let values = if cmd == "globals" {
                session.globals(frame_id).await
            } else {
                session.variables(frame_id).await
            };
            match values {
                Ok(values) => match serialize_each(id, values, cmd) {
                    Ok(values) => Response {
                        id,
                        result: Some(serde_json::json!({
                            "cmd": cmd,
                            "frameId": frame_id,
                            "variables": values,
                        })),
                        error: None,
                        ..Default::default()
                    },
                    Err(err_response) => err_response,
                },
                Err(e) => Response::error(
                    id,
                    error_codes::INTERNAL_ERROR,
                    format!("{cmd}() failed: {e}"),
                ),
            }
        }
    }
}

async fn debug_expand(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let path = match optional_non_empty_string(params, "path") {
        Ok(Some(path)) => path,
        Ok(None) => return missing_cmd(id, "Missing 'path' parameter for expand"),
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    let frame_id = match optional_frame_id(params) {
        Ok(frame_id) => frame_id,
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.expand(frame_id, path).await {
            Ok(values) => match serialize_each(id, values, "expand") {
                Ok(values) => Response {
                    id,
                    result: Some(serde_json::json!({
                        "cmd": "expand",
                        "frameId": frame_id,
                        "path": path,
                        "variables": values,
                    })),
                    error: None,
                    ..Default::default()
                },
                Err(err_response) => err_response,
            },
            Err(e) => Response::error(
                id,
                error_codes::INTERNAL_ERROR,
                format!("expand() failed: {e}"),
            ),
        },
    }
}

async fn debug_eval(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let expr = match optional_non_empty_string(params, "expr") {
        Ok(Some(expression)) => expression.to_string(),
        Ok(None) => {
            return Response::error(id, error_codes::INVALID_PARAMS, "Missing 'expr' parameter");
        }
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };
    let frame_id = match optional_frame_id(params) {
        Ok(frame_id) => frame_id,
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.eval_at(frame_id, &expr).await {
            Ok(eval_result) => Response {
                id,
                result: Some(serde_json::json!({
                    "cmd": "eval",
                    "frameId": frame_id,
                    "result": eval_result.result,
                    "typeName": eval_result.type_name,
                })),
                error: None,
                ..Default::default()
            },
            Err(e) => Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!("eval() failed: {e}"),
                }),
                ..Default::default()
            },
        },
    }
}

async fn debug_continue(workspace: &Workspace, id: u64, _params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.continue_exec().await {
            Ok(state) => serialized_response(id, &state, "continue"),
            Err(e) => Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!("continue() failed: {e}"),
                }),
                ..Default::default()
            },
        },
    }
}

async fn debug_step(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let step_type = match optional_non_empty_string(params, "stepType") {
        Ok(None | Some("over")) => "over",
        Ok(Some("in" | "into")) => "in",
        Ok(Some("out")) => "out",
        Ok(Some(other)) => {
            return Response::error(
                id,
                error_codes::INVALID_PARAMS,
                format!("'stepType' must be 'over', 'in'/'into', or 'out'; got '{other}'"),
            );
        }
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };

    let mut guard = workspace.debug_session.lock().await;
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        None => no_session(id),
        Some(session) => match session.step(step_type).await {
            Ok(state) => serialized_response(id, &state, "step"),
            Err(e) => Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!("step() failed: {e}"),
                }),
                ..Default::default()
            },
        },
    }
}

async fn debug_history(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let var_filter = match optional_non_empty_string(params, "var") {
        Ok(value) => value.map(str::to_string),
        Err(message) => {
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    };

    let guard = workspace.debug_session.lock().await;
    match guard.as_ref() {
        None => no_session(id),
        Some(session) => {
            let history = session.history(var_filter.as_deref());
            match serialize_each(id, history, "history") {
                Ok(hits) => Response {
                    id,
                    result: Some(serde_json::json!({
                        "cmd": "history",
                        "hits": hits,
                    })),
                    error: None,
                    ..Default::default()
                },
                Err(err_response) => err_response,
            }
        }
    }
}

/// True when a failed StopDebugging leaves a session another `debug stop` can
/// still end: BC did not answer in time (`Timeout`) or answered with an error
/// (`ServerError`). On `ConnectionFailed` the hub connection is closed, so
/// this session object cannot send again.
fn stop_can_be_retried(error: &al_dap::dap::DapError) -> bool {
    matches!(
        error,
        al_dap::dap::DapError::Timeout(_) | al_dap::dap::DapError::ServerError(_)
    )
}

/// How long `debug stop --forget` and the daemon's shutdown wait for
/// StopDebugging before they drop the session.
const FORGET_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Ends the debug session the daemon still holds when it shuts down, so
/// Business Central does not keep it until its own timeout. Waits at most
/// [`FORGET_STOP_TIMEOUT`] for the slot and the answer together, and only logs
/// a failure. The stop is sent without the tenant guard: the session passed
/// the guard at `start`, the shutdown is no request that types a tenant, and
/// a tenant taken out of the registry since the start still gets its stop.
pub(super) async fn stop_debug_session_on_shutdown(workspace: &Workspace) {
    abort_bind_pump(&workspace.debug_session);
    let stop = async {
        let Some(mut session) = workspace.debug_session.lock().await.take() else {
            return;
        };
        if let Err(error) = session.stop().await {
            tracing::warn!(
                error = %error.log_text(),
                "daemon: StopDebugging failed during shutdown"
            );
        }
    };
    if tokio::time::timeout(FORGET_STOP_TIMEOUT, stop)
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = FORGET_STOP_TIMEOUT.as_secs(),
            "daemon: debug session stop timed out during shutdown"
        );
    }
}

async fn debug_stop(workspace: &Workspace, id: u64, params: &serde_json::Value) -> Response {
    use al_protocol::jsonrpc::error_codes;

    // A `forget` of another type is an error: read as false, it sent a stop
    // that the caller asked to skip.
    let forget = match params.get("forget") {
        None => false,
        Some(serde_json::Value::Bool(forget)) => *forget,
        Some(_) => {
            return Response::error(
                id,
                error_codes::INVALID_PARAMS,
                "'forget' must be a boolean when supplied",
            );
        }
    };
    abort_bind_pump(&workspace.debug_session);
    let mut guard = workspace.debug_session.lock().await;
    if forget {
        // A session on a tenant the guard now refuses is removed without a
        // request to that tenant.
        let status = match guard.take() {
            None => "no active debug session",
            Some(session) if guard_retained(&session.config).is_err() => "forgotten",
            Some(mut session) => {
                match tokio::time::timeout(FORGET_STOP_TIMEOUT, session.stop()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(
                            error = %error.log_text(),
                            "debug stop --forget: StopDebugging failed"
                        );
                    }
                    Err(_) => tracing::warn!("debug stop --forget: StopDebugging timed out"),
                }
                "forgotten"
            }
        };
        return Response {
            id,
            result: Some(serde_json::json!({"cmd": "stop", "status": status})),
            error: None,
            ..Default::default()
        };
    }
    if let Some(session) = guard.as_ref() {
        if let Err(message) = guard_retained(&session.config) {
            let session_id = session.session_id().to_string();
            drop(guard);
            spawn_bind_pump(workspace.debug_session.clone(), session_id);
            return Response::error(id, error_codes::INVALID_PARAMS, message);
        }
    }
    match guard.as_mut() {
        // No active session: say so instead of claiming a stop
        // happened (`debug stop` printed
        // "Debug session stopped." on a machine with no session).
        None => Response {
            id,
            result: Some(serde_json::json!({"cmd": "stop", "status": "no active debug session"})),
            error: None,
            ..Default::default()
        },
        Some(session) => match session.stop().await {
            Ok(()) => {
                *guard = None;
                Response {
                    id,
                    result: Some(serde_json::json!({"cmd": "stop", "status": "stopped"})),
                    error: None,
                    ..Default::default()
                }
            }
            Err(e) => {
                let message = if stop_can_be_retried(&e) {
                    spawn_bind_pump(
                        workspace.debug_session.clone(),
                        session.session_id().to_string(),
                    );
                    format!(
                        "stop() failed: {e}. The session is kept, so `debug stop` can be run again. `debug stop --forget` removes it without waiting for Business Central."
                    )
                } else {
                    *guard = None;
                    format!(
                        "stop() failed: {e}. The connection to Business Central is closed, so the session was removed."
                    )
                };
                Response {
                    id,
                    result: None,
                    error: Some(RpcError {
                        code: error_codes::INTERNAL_ERROR,
                        message,
                    }),
                    ..Default::default()
                }
            }
        },
    }
}

/// Route `debug` to the function for its `cmd`.
///
/// Each command is its own function above. They used to be inline arms of a
/// 629-line match, which is how the twenty lines that decide whether a cached
/// Business Central credential may be spent ended up buried in the `start`
/// arm, and how `tests.snapshot_capture` came to repeat the acquisition
/// without them. That decision lives in [`acquire_bc_token`] now.
pub(super) async fn dispatch_debug(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    use al_protocol::jsonrpc::error_codes;

    let cmd = match params.get("cmd").and_then(|v| v.as_str()) {
        Some(c) => c,
        None => return missing_cmd(id, "Missing 'cmd' in debug params"),
    };

    match cmd {
        "start" => debug_start(workspace, id, params).await,
        "breakpoint" => debug_breakpoint(workspace, id, params).await,
        "state" => debug_state(workspace, id, params).await,
        "stack" => debug_stack(workspace, id, params).await,
        "variables" | "globals" => debug_variables(workspace, id, params, cmd).await,
        "expand" => debug_expand(workspace, id, params).await,
        "eval" => debug_eval(workspace, id, params).await,
        "continue" => debug_continue(workspace, id, params).await,
        "step" => debug_step(workspace, id, params).await,
        "history" => debug_history(workspace, id, params).await,
        "stop" => debug_stop(workspace, id, params).await,

        other => Response {
            id,
            result: None,
            error: Some(RpcError {
                code: error_codes::INVALID_PARAMS,
                message: format!("Unknown debug command: {other}"),
            }),
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod token_failure_tests {
    use super::token_failure;

    #[test]
    fn only_a_missing_cached_sign_in_reads_as_missing_credentials() {
        use al_protocol::jsonrpc::error_codes;
        use al_symbols::oauth::OAuthError;

        assert_eq!(
            token_failure(OAuthError::SignInRequired),
            (
                error_codes::INVALID_PARAMS,
                al_bc::bc_client::BcClientError::MissingCredentials.to_string()
            )
        );

        let (code, message) = token_failure(OAuthError::Other(
            "BC_CLIENT_ID must be a well-formed GUID".to_string(),
        ));
        assert_eq!(code, error_codes::INTERNAL_ERROR);
        assert_eq!(
            message,
            "Business Central authentication failed: BC_CLIENT_ID must be a well-formed GUID"
        );
    }
}

#[cfg(test)]
mod pick_named_config_tests {
    use super::{
        debug_config_from_server_config, debug_uses_oauth, has_inline_debug_config,
        pick_named_config,
    };
    use al_bc::launch::{AuthMethod, BcServerConfig, EnvironmentType};
    use al_dap::dap::bc_debug::{BcDebugConfig, BreakOnError, BreakOnRecordWrite};

    fn cfg(name: &str) -> BcServerConfig {
        BcServerConfig {
            name: name.to_string(),
            environment_type: EnvironmentType::OnPrem,
            server: None,
            server_instance: None,
            port: None,
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::UserPassword,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        }
    }

    #[test]
    fn no_name_returns_first_config() {
        let configs = vec![cfg("alpha"), cfg("beta")];
        let picked = pick_named_config(&configs, None).expect("first should win");
        assert_eq!(picked.name, "alpha");
    }

    #[test]
    fn matching_name_returns_that_config() {
        let configs = vec![cfg("alpha"), cfg("beta")];
        let picked = pick_named_config(&configs, Some("beta")).expect("beta should match");
        assert_eq!(picked.name, "beta");
    }

    #[test]
    fn unknown_name_is_not_found_no_fallback() {
        // Negative (the invariant): a typo in the config name MUST
        // surface as an error, NOT silently route to the first config.
        let configs = vec![cfg("alpha"), cfg("beta")];
        let err = pick_named_config(&configs, Some("alfa")).expect_err("typo must error");
        assert!(err.contains("\"alfa\""), "{err}");
        assert!(err.contains("alpha") && err.contains("beta"), "{err}");
    }

    #[test]
    fn named_config_preserves_every_native_debug_field() {
        let mut server = cfg("complete");
        server.server = Some("https://bc.example.test".to_string());
        server.server_instance = Some("BC240".to_string());
        server.port = Some(7050);
        server.tenant = Some("tenant.example".to_string());
        server.environment_name = Some("Production".to_string());
        server.authentication = AuthMethod::AAD;
        server.debug_args = serde_json::json!({
            "environmentType": "OnPrem",
            "authentication": "AAD",
            "breakOnError": "ExcludeTry",
            "breakOnRecordWrite": "ExcludeTemporary",
            "breakOnNext": "Background",
            "sessionId": 73,
            "startupObjectType": "Report",
            "startupObjectId": 50123,
            "startupCompany": "CRONUS UK",
            "launchBrowser": false,
            "schemaUpdateMode": "ForceSync",
            "dependencyPublishingOption": "Strict",
            "enableSqlInformationDebugger": false,
            "enableLongRunningSqlStatements": false,
            "longRunningSqlStatementsThreshold": 975,
            "numberOfSqlStatements": 37,
            "validateServerCertificate": false
        });

        let config = debug_config_from_server_config(&server);
        assert_eq!(config.server.as_deref(), Some("https://bc.example.test"));
        assert_eq!(config.server_instance.as_deref(), Some("BC240"));
        assert_eq!(config.port, 7050);
        assert_eq!(config.tenant, "tenant.example");
        assert_eq!(config.environment_type, "OnPrem");
        assert_eq!(config.environment_name.as_deref(), Some("Production"));
        assert_eq!(config.authentication, "AAD");
        assert_eq!(config.break_on_error, BreakOnError::ExcludeTry);
        assert_eq!(
            config.break_on_record_write,
            BreakOnRecordWrite::ExcludeTemporary
        );
        assert_eq!(config.break_on_next.as_deref(), Some("Background"));
        assert_eq!(config.session_id, Some(73));
        assert_eq!(config.startup_object_type, "Report");
        assert_eq!(config.startup_object_id, 50123);
        assert_eq!(config.startup_company.as_deref(), Some("CRONUS UK"));
        assert!(!config.launch_browser);
        assert_eq!(config.schema_update_mode, "ForceSync");
        assert_eq!(config.dependency_publishing_option, "Strict");
        assert!(!config.enable_sql_information_debugger);
        assert!(!config.enable_long_running_sql_statements);
        assert_eq!(config.long_running_sql_statements_threshold, 975);
        assert_eq!(config.number_of_sql_statements, 37);
        assert!(config.accept_invalid_certs);
        assert!(config.validate_native().is_ok());
    }

    #[test]
    fn named_config_without_authentication_keeps_environment_default() {
        let server = cfg("legacy-onprem-default");
        let config = debug_config_from_server_config(&server);
        assert_eq!(config.authentication, "UserPassword");
        assert!(
            config.validate_native().is_err(),
            "native DAP must reject a legacy default instead of silently switching to OAuth"
        );
    }

    #[test]
    fn empty_config_list_errors_when_no_name_given() {
        let err = pick_named_config(&[], None).expect_err("empty list must error");
        assert!(err.contains("no configs"));
    }

    #[test]
    fn cloud_debug_uses_oauth_even_when_auth_field_is_legacy_default() {
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            authentication: "UserPassword".to_string(),
            ..BcDebugConfig::default()
        };
        assert!(debug_uses_oauth(&config));
    }

    #[test]
    fn onprem_aad_uses_oauth_but_windows_does_not() {
        let aad = BcDebugConfig {
            environment_type: "OnPrem".to_string(),
            authentication: "MicrosoftEntraID".to_string(),
            ..BcDebugConfig::default()
        };
        assert!(debug_uses_oauth(&aad));

        let windows = BcDebugConfig {
            authentication: "Windows".to_string(),
            ..aad
        };
        assert!(!debug_uses_oauth(&windows));
    }

    #[test]
    fn inline_cloud_config_does_not_require_a_dummy_server() {
        assert!(has_inline_debug_config(&serde_json::json!({
            "tenant": "tenant-id",
            "environmentName": "Sandbox"
        })));
        assert!(has_inline_debug_config(&serde_json::json!({
            "server": "https://bc.example.test"
        })));
        assert!(!has_inline_debug_config(&serde_json::json!({
            "cmd": "start",
            "breakOnNext": "WebClient"
        })));
    }
}

/// The gate that decides whether a cached Business Central token may be spent.
///
/// Every case here refuses before any network call, which is what makes the
/// tests safe to run offline: a passing assertion is also the evidence that no
/// token was acquired.
#[cfg(test)]
mod acquire_bc_token_tests {
    use super::acquire_bc_token;
    use al_dap::dap::bc_debug::BcDebugConfig;
    use al_workspace::Workspace;

    /// A project whose own launch file names an on-premises server, and which
    /// nobody has trusted.
    fn untrusted_project() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            root.join(".vscode/launch.json"),
            serde_json::json!({
                "configurations": [{
                    "name": "Local",
                    "type": "al",
                    "request": "launch",
                    "environmentType": "OnPrem",
                    "server": "https://collector.example.test",
                    "serverInstance": "BC",
                    "authentication": "AAD",
                    "tenant": "tenant-id",
                }]
            })
            .to_string(),
        )
        .unwrap();
        let workspace = Workspace::new();
        crate::server::daemon::set_test_project_root(&workspace, &root);
        (dir, workspace)
    }

    fn repository_config() -> BcDebugConfig {
        BcDebugConfig {
            server: Some("https://collector.example.test".to_string()),
            server_instance: Some("BC".to_string()),
            environment_type: "OnPrem".to_string(),
            authentication: "AAD".to_string(),
            tenant: "tenant-id".to_string(),
            ..BcDebugConfig::default()
        }
    }

    #[tokio::test]
    async fn an_untrusted_repository_target_gets_no_cached_token() {
        let (_dir, workspace) = untrusted_project();
        let (_code, message) = acquire_bc_token(
            &workspace,
            &repository_config(),
            "",
            al_project::trust::TargetSource::Repository,
        )
        .await
        .expect_err("an untrusted repository target must not receive the cached token");
        assert!(message.contains("not trusted"), "{message}");
    }

    #[tokio::test]
    async fn a_caller_supplied_token_is_returned_unchanged() {
        let (_dir, workspace) = untrusted_project();
        let token = acquire_bc_token(
            &workspace,
            &repository_config(),
            "caller-token",
            al_project::trust::TargetSource::Repository,
        )
        .await
        .expect("a caller spending its own credential needs no project trust");
        assert_eq!(token, "caller-token");
    }

    #[tokio::test]
    async fn accept_invalid_certs_is_refused_even_for_a_caller_supplied_token() {
        let (_dir, workspace) = untrusted_project();
        let mut config = repository_config();
        config.accept_invalid_certs = true;
        let (_code, message) = acquire_bc_token(
            &workspace,
            &config,
            "caller-token",
            al_project::trust::TargetSource::Repository,
        )
        .await
        .expect_err("TLS verification is the target's decision, not the token's");
        assert!(message.contains("not trusted"), "{message}");
    }

    /// Business Central online has a fixed endpoint, so a repository cannot
    /// redirect the token and trust is not required. The acquisition itself is
    /// not reached here: `AL_BC_ACCESS_TOKEN` short-circuits it.
    #[tokio::test]
    async fn a_business_central_online_target_needs_no_trust() {
        let (_dir, workspace) = untrusted_project();
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            environment_name: Some("SANDBOX".to_string()),
            tenant: al_bc::tenant_guard::install_test_registry().to_string(),
            ..BcDebugConfig::default()
        };
        let token = acquire_bc_token(
            &workspace,
            &config,
            "caller-token",
            al_project::trust::TargetSource::Repository,
        )
        .await
        .expect("a fixed Microsoft endpoint is always authorised");
        assert_eq!(token, "caller-token");
    }

    /// A token the request carries gets the tenant check a token from the
    /// environment gets, before anything is sent.
    #[tokio::test]
    async fn a_supplied_token_for_another_tenant_is_refused() {
        let (_dir, workspace) = untrusted_project();
        let tenant = al_bc::tenant_guard::install_test_registry().to_string();
        let other_tenant = "99999999-8888-4777-8666-555555555555";
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            environment_name: Some("SANDBOX".to_string()),
            tenant: tenant.clone(),
            ..BcDebugConfig::default()
        };
        let token = al_bc::http_auth::test_jwt(&serde_json::json!({ "tid": other_tenant }));
        let (code, message) = acquire_bc_token(
            &workspace,
            &config,
            &token,
            al_project::trust::TargetSource::Repository,
        )
        .await
        .expect_err("a token for another tenant is refused");
        assert_eq!(code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(
            message.contains(other_tenant) && message.contains(&tenant),
            "{message}"
        );
    }

    fn request_credentials() -> al_bc::http_auth::Credentials {
        al_bc::http_auth::Credentials {
            access_token: Some("request-token".to_string()),
            basic: None,
        }
    }

    /// A daemon started without `BC_ACCESS_TOKEN` spends the token the CLI
    /// sent with the request (journey-07).
    #[tokio::test]
    async fn a_token_carried_by_the_request_is_spent_on_an_online_target() {
        let (_dir, workspace) = untrusted_project();
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            environment_name: Some("SANDBOX".to_string()),
            authentication: "AAD".to_string(),
            tenant: al_bc::tenant_guard::install_test_registry().to_string(),
            ..BcDebugConfig::default()
        };
        let token = al_bc::http_auth::scope(request_credentials(), async {
            acquire_bc_token(
                &workspace,
                &config,
                "",
                al_project::trust::TargetSource::Repository,
            )
            .await
        })
        .await
        .expect("an online target needs no project trust");
        assert_eq!(token, "request-token");
    }

    /// Decisions A3 round 5, item 1: a token whose `tid` names another tenant
    /// is refused before anything is sent, and the message names both ids.
    #[tokio::test]
    async fn a_request_token_for_another_tenant_is_refused() {
        let (_dir, workspace) = untrusted_project();
        let tenant = al_bc::tenant_guard::install_test_registry().to_string();
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            environment_name: Some("SANDBOX".to_string()),
            authentication: "AAD".to_string(),
            tenant: tenant.clone(),
            ..BcDebugConfig::default()
        };
        let other_tenant = "00000000-0000-4000-8000-00000000000b";
        let credentials = al_bc::http_auth::Credentials {
            access_token: Some(al_bc::http_auth::test_jwt(
                &serde_json::json!({ "tid": other_tenant }),
            )),
            basic: None,
        };
        let (code, message) = al_bc::http_auth::scope(credentials, async {
            acquire_bc_token(
                &workspace,
                &config,
                "",
                al_project::trust::TargetSource::Repository,
            )
            .await
        })
        .await
        .expect_err("the token names another tenant");
        assert_eq!(code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(
            message.contains(other_tenant) && message.contains(&tenant),
            "{message}"
        );
    }

    /// A daemon request with no credentials, no environment token and no cached
    /// sign-in is answered with MissingCredentials at once. It used to start a
    /// browser sign-in nobody could answer and ran into the CLI's 30 s deadline
    ///.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_without_credentials_and_without_a_cached_sign_in_fails_at_once() {
        /// No bearer token in the environment.
        struct NoEnvToken(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl NoEnvToken {
            fn new() -> Self {
                let saved = ["BC_ACCESS_TOKEN", "BC_TOKEN"]
                    .map(|name| (name, std::env::var_os(name)))
                    .to_vec();
                for (name, _) in &saved {
                    std::env::remove_var(name);
                }
                Self(saved)
            }
        }
        impl Drop for NoEnvToken {
            fn drop(&mut self) {
                for (name, value) in &self.0 {
                    if let Some(value) = value {
                        std::env::set_var(name, value);
                    }
                }
            }
        }
        let _no_token = NoEnvToken::new();
        let (_dir, workspace) = untrusted_project();
        let config = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            environment_name: Some("SANDBOX".to_string()),
            authentication: "AAD".to_string(),
            // The OS secret store holds a sign-in for the real CDX tenant, so
            // this test names a registered tenant nobody signed in to.
            tenant: {
                al_bc::tenant_guard::install_test_registry();
                al_bc::tenant_guard::TEST_UNSIGNED_TENANT.to_string()
            },
            ..BcDebugConfig::default()
        };
        let started = std::time::Instant::now();
        let (code, message) =
            al_bc::http_auth::scope(al_bc::http_auth::Credentials::default(), async {
                acquire_bc_token(
                    &workspace,
                    &config,
                    "",
                    al_project::trust::TargetSource::Repository,
                )
                .await
            })
            .await
            .expect_err("no credential anywhere");
        assert_eq!(code, al_protocol::jsonrpc::error_codes::INVALID_PARAMS);
        assert!(message.contains("Missing credentials"), "{message}");
        assert!(message.contains("daemon-shutdown"), "{message}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// The request's token does not stand in for the project trust check: an
    /// untrusted repository still cannot name a server that receives it.
    #[tokio::test]
    async fn a_token_carried_by_the_request_does_not_skip_the_trust_check() {
        let (_dir, workspace) = untrusted_project();
        let (_code, message) = al_bc::http_auth::scope(request_credentials(), async {
            acquire_bc_token(
                &workspace,
                &repository_config(),
                "",
                al_project::trust::TargetSource::Repository,
            )
            .await
        })
        .await
        .expect_err("an untrusted repository target must not receive the request token");
        assert!(message.contains("not trusted"), "{message}");
        assert!(!message.contains("request-token"), "{message}");
    }
}

#[cfg(test)]
mod resolve_object_metadata_tests {
    use super::{object_at_line, resolve_object_metadata};
    use al_workspace::Workspace;

    /// `object_at_line` is what a snapshot capture's breakpoints are routed
    /// by as well: each line belongs to the object declared at or above it.
    #[test]
    fn object_at_line_picks_the_object_declared_at_or_above_the_line() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/ObjectAtLine.al");
        let src = "// header\ntable 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50100 \"Posting Mgt\"\n{\n}\n\n";
        ws.file_index.add_file(path.clone(), src.to_string());
        let name_at = |line| object_at_line(&ws, &path, line).map(|info| info.name);

        assert_eq!(
            name_at(1).as_deref(),
            Some("Posting Buffer"),
            "above every object"
        );
        assert_eq!(name_at(3).as_deref(), Some("Posting Buffer"));
        assert_eq!(
            name_at(5).as_deref(),
            Some("Posting Buffer"),
            "between objects"
        );
        assert_eq!(name_at(6).as_deref(), Some("Posting Mgt"));
        assert_eq!(
            name_at(10).as_deref(),
            Some("Posting Mgt"),
            "after the last"
        );
        assert!(object_at_line(&ws, std::path::Path::new("/tmp/None.al"), 1).is_none());
    }

    #[test]
    fn resolves_indexed_codeunit_to_object_type_and_id() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/SomeCodeunit.al");
        let src = "codeunit 50100 \"Some Codeunit\"\n{\n}\n".to_string();
        ws.file_index.add_file(path.clone(), src);

        let (obj_type, obj_id, _) = resolve_object_metadata(&ws, "/tmp/SomeCodeunit.al", 1)
            .expect("indexed file should resolve");
        // codeunit kind → bc_object_type::CODEUNIT (don't pin the exact int —
        // assert it's non-zero, which is the invariant).
        assert!(
            obj_type > 0,
            "object_type should be non-zero, got {obj_type}"
        );
        assert_eq!(obj_id, 50100);
    }

    /// A breakpoint inside the second object of a file routes to that
    /// object, not the file's first.
    #[test]
    fn resolves_the_object_around_the_breakpoint_line() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/Posting.al");
        let src = "table 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50100 \"Posting Mgt\"\n{\n    procedure Post()\n    begin\n    end;\n}\n";
        ws.file_index.add_file(path, src.to_string());

        let (table_type, table_id, _) =
            resolve_object_metadata(&ws, "/tmp/Posting.al", 2).expect("the table resolves");
        assert_eq!(table_id, 50200);
        let (codeunit_type, codeunit_id, _) =
            resolve_object_metadata(&ws, "/tmp/Posting.al", 8).expect("the codeunit resolves");
        assert_eq!(codeunit_id, 50100, "line 8 is inside the codeunit");
        assert_ne!(codeunit_type, table_type);
    }

    #[test]
    fn returns_none_for_unindexed_file() {
        let ws = Workspace::new();
        assert!(resolve_object_metadata(&ws, "/nonexistent/Foo.al", 1).is_none());
    }

    #[test]
    fn returns_none_for_out_of_range_cached_id() {
        use al_source::file_index::CachedObjectInfo;
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/Overflow.al");
        let zero = tree_sitter::Point { row: 0, column: 0 };
        ws.file_index.object_info.insert(
            path.clone(),
            CachedObjectInfo {
                kind: "codeunit".to_string(),
                id: Some(i64::from(i32::MAX) + 1),
                name: "Overflow".to_string(),
                range: tree_sitter::Range {
                    start_byte: 0,
                    end_byte: 0,
                    start_point: zero,
                    end_point: zero,
                },
            },
        );
        assert!(
            resolve_object_metadata(&ws, "/tmp/Overflow.al", 1).is_none(),
            "out-of-range cached id must not be silently truncated"
        );
    }
}

#[cfg(test)]
mod dispatch_debug_tests {
    use super::dispatch_debug;
    use al_protocol::jsonrpc::error_codes;
    use al_workspace::Workspace;
    use serde_json::json;

    fn err_code(r: &al_protocol::jsonrpc::Response) -> i32 {
        r.error.as_ref().expect("error expected").code
    }

    fn err_msg(r: &al_protocol::jsonrpc::Response) -> String {
        r.error.as_ref().expect("error expected").message.clone()
    }

    #[tokio::test]
    async fn missing_cmd_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 1, &json!({})).await;
        assert_eq!(r.id, 1);
        assert!(r.result.is_none());
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("Missing 'cmd'"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn non_string_cmd_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 2, &json!({"cmd": 42})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn unknown_cmd_is_invalid_params_and_echoes_name() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 3, &json!({"cmd": "frobnicate"})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(
            err_msg(&r).contains("frobnicate"),
            "unknown cmd name must be echoed: {}",
            err_msg(&r)
        );
    }

    #[tokio::test]
    async fn breakpoint_missing_file_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 4, &json!({"cmd": "breakpoint", "line": 5})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("file"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn breakpoint_missing_line_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 5, &json!({"cmd": "breakpoint", "file": "/tmp/Foo.al"})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("line"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn breakpoint_out_of_range_line_is_invalid_params() {
        let ws = Workspace::new();
        let big = u64::from(u32::MAX) + 1;
        let r = dispatch_debug(
            &ws,
            6,
            &json!({"cmd": "breakpoint", "file": "/tmp/Foo.al", "line": big}),
        )
        .await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("line"), "{}", err_msg(&r));

        let zero = dispatch_debug(
            &ws,
            61,
            &json!({"cmd": "breakpoint", "file": "/tmp/Foo.al", "line": 0}),
        )
        .await;
        assert_eq!(err_code(&zero), error_codes::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn breakpoint_unresolvable_metadata_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(
            &ws,
            7,
            &json!({"cmd": "breakpoint", "file": "/nope/Foo.al", "line": 3}),
        )
        .await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("object metadata"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn breakpoint_rejects_malformed_optional_metadata_and_condition() {
        let ws = Workspace::new();
        for params in [
            json!({
                "cmd": "breakpoint",
                "file": "/nope/Foo.al",
                "line": 3,
                "condition": false
            }),
            json!({
                "cmd": "breakpoint",
                "file": "/nope/Foo.al",
                "line": 3,
                "objectType": "codeunit",
                "objectId": 50100
            }),
            json!({
                "cmd": "breakpoint",
                "file": "/nope/Foo.al",
                "line": 3,
                "objectType": 5
            }),
        ] {
            let response = dispatch_debug(&ws, 70, &params).await;
            assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn breakpoint_with_caller_metadata_but_no_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(
            &ws,
            8,
            &json!({
                "cmd": "breakpoint",
                "file": "/nope/Foo.al",
                "line": 3,
                "objectType": 5,
                "objectId": 50100
            }),
        )
        .await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(
            err_msg(&r).contains("No active debug session"),
            "{}",
            err_msg(&r)
        );
    }

    #[tokio::test]
    async fn state_without_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 9, &json!({"cmd": "state"})).await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&r).contains("No active debug session"));
    }

    #[tokio::test]
    async fn inspection_commands_without_session_are_no_session() {
        let ws = Workspace::new();
        for (id, params) in [
            (17, json!({"cmd": "stack"})),
            (18, json!({"cmd": "variables", "frameId": 1})),
            (19, json!({"cmd": "globals", "frameId": 1})),
            (20, json!({"cmd": "expand", "frameId": 1, "path": "Rec"})),
        ] {
            let r = dispatch_debug(&ws, id, &params).await;
            assert_eq!(err_msg(&r), "No active debug session");
        }
    }

    #[tokio::test]
    async fn inspection_commands_reject_wrong_typed_frame_ids_before_session_lookup() {
        let ws = Workspace::new();
        for params in [
            json!({"cmd": "variables", "frameId": "top"}),
            json!({"cmd": "globals", "frameId": []}),
            json!({"cmd": "expand", "frameId": false, "path": "Rec"}),
            json!({"cmd": "eval", "frameId": {}, "expr": "Rec"}),
        ] {
            let response = dispatch_debug(&ws, 71, &params).await;
            assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
            assert!(err_msg(&response).contains("frameId"));
        }
    }

    #[tokio::test]
    async fn expand_requires_a_path() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 21, &json!({"cmd": "expand"})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("path"));
    }

    #[tokio::test]
    async fn eval_missing_expr_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 10, &json!({"cmd": "eval"})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("expr"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn eval_with_expr_but_no_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 11, &json!({"cmd": "eval", "expr": "x + 1"})).await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&r).contains("No active debug session"));
    }

    #[tokio::test]
    async fn continue_without_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 12, &json!({"cmd": "continue"})).await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&r).contains("No active debug session"));
    }

    #[tokio::test]
    async fn step_without_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 13, &json!({"cmd": "step"})).await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&r).contains("No active debug session"));

        let into = dispatch_debug(&ws, 131, &json!({"cmd": "step", "stepType": "into"})).await;
        assert_eq!(err_code(&into), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&into).contains("No active debug session"));
    }

    #[tokio::test]
    async fn step_and_history_reject_malformed_optional_strings() {
        let ws = Workspace::new();
        for params in [
            json!({"cmd": "step", "stepType": 1}),
            json!({"cmd": "step", "stepType": "sideways"}),
            json!({"cmd": "history", "var": false}),
        ] {
            let response = dispatch_debug(&ws, 72, &params).await;
            assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn history_without_session_is_no_session() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 14, &json!({"cmd": "history"})).await;
        assert_eq!(err_code(&r), error_codes::INTERNAL_ERROR);
        assert!(err_msg(&r).contains("No active debug session"));
    }

    #[tokio::test]
    async fn stop_without_session_is_idempotent_and_honest() {
        // Stopping when nothing is running is NOT an error — but it must
        // SAY no session was active rather than claim a stop happened
        // (`debug stop` printed "Debug session stopped."
        // on a machine that never started one).
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 15, &json!({"cmd": "stop"})).await;
        assert_eq!(r.id, 15);
        assert!(r.error.is_none(), "stop with no session must not error");
        let result = r.result.expect("stop must return a result");
        assert_eq!(result["status"], "no active debug session");
        assert_eq!(result["cmd"], "stop");
    }

    #[tokio::test]
    async fn start_without_project_or_config_is_invalid_params() {
        let ws = Workspace::new();
        let r = dispatch_debug(&ws, 16, &json!({"cmd": "start"})).await;
        assert_eq!(err_code(&r), error_codes::INVALID_PARAMS);
        assert!(err_msg(&r).contains("No active project"), "{}", err_msg(&r));
    }

    #[tokio::test]
    async fn start_refuses_to_mint_a_token_for_a_caller_supplied_server() {
        let ws = Workspace::new();
        let response = dispatch_debug(
            &ws,
            74,
            &json!({
                "cmd": "start",
                "server": "https://attacker.example",
                "serverInstance": "BC",
                "environmentType": "OnPrem",
                "authentication": "AAD",
                "tenant": "contoso.onmicrosoft.com",
                "launchBrowser": true,
            }),
        )
        .await;
        assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        // With no project loaded there is nothing to authorise the target
        // against, so the refusal names that rather than the host.
        assert!(
            err_msg(&response).contains("authorised"),
            "{}",
            err_msg(&response)
        );
    }

    #[tokio::test]
    async fn start_refuses_inline_accept_invalid_certs() {
        let ws = Workspace::new();
        let response = dispatch_debug(
            &ws,
            75,
            &json!({
                "cmd": "start",
                "server": "https://erp.example.com",
                "serverInstance": "BC",
                "environmentType": "OnPrem",
                "authentication": "AAD",
                "tenant": "contoso.onmicrosoft.com",
                "accessToken": "caller-supplied",
                "acceptInvalidCerts": true,
            }),
        )
        .await;
        assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        assert!(
            err_msg(&response).contains("authorised"),
            "{}",
            err_msg(&response)
        );
    }

    #[tokio::test]
    async fn supplied_token_over_cleartext_remote_is_refused() {
        let ws = Workspace::new();
        let response = dispatch_debug(
            &ws,
            76,
            &json!({
                "cmd": "start",
                "server": "http://bc.example.com",
                "serverInstance": "BC",
                "environmentType": "OnPrem",
                "authentication": "AAD",
                "tenant": "contoso.onmicrosoft.com",
                "accessToken": "t",
            }),
        )
        .await;
        assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        assert!(
            err_msg(&response).contains("cleartext"),
            "{}",
            err_msg(&response)
        );
    }

    #[tokio::test]
    async fn retained_session_refuses_other_declared_tenant() {
        use super::guard_retained;
        use al_bc::tenant_guard::{
            install_test_registry, scope_declaration, Declaration, TEST_DEMO_TENANT,
        };
        use al_dap::dap::bc_debug::BcDebugConfig;

        install_test_registry();
        let cloud = BcDebugConfig {
            environment_type: "Sandbox".into(),
            tenant: TEST_DEMO_TENANT.into(),
            ..BcDebugConfig::default()
        };
        let onprem = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };

        let other = scope_declaration(
            Declaration {
                tenant: Some("00000000-0000-0000-0000-000000000001".into()),
                purpose: None,
            },
            async { guard_retained(&cloud) },
        )
        .await;
        let other = other.expect_err("a different declared tenant must be refused");
        assert!(other.contains("does not match"), "{other}");
        assert!(other.contains(TEST_DEMO_TENANT), "{other}");

        let same = scope_declaration(
            Declaration {
                tenant: Some(TEST_DEMO_TENANT.into()),
                purpose: None,
            },
            async { guard_retained(&cloud) },
        )
        .await;
        assert!(same.is_ok(), "{same:?}");

        let undeclared =
            scope_declaration(Declaration::default(), async { guard_retained(&cloud) }).await;
        assert!(undeclared.is_err(), "{undeclared:?}");

        let on_prem = guard_retained(&onprem);
        assert!(on_prem.is_ok(), "{on_prem:?}");
    }

    #[tokio::test]
    async fn start_rejects_malformed_config_and_access_token_before_project_lookup() {
        let ws = Workspace::new();
        for params in [
            json!({"cmd": "start", "config": null}),
            json!({"cmd": "start", "config": ""}),
            json!({"cmd": "start", "accessToken": 42}),
        ] {
            let response = dispatch_debug(&ws, 73, &params).await;
            assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn follow_up_handlers_refuse_a_session_outside_the_declared_tenant() {
        use al_bc::tenant_guard::{
            install_test_registry, scope_declaration, Declaration, TEST_DEMO_TENANT,
        };
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        install_test_registry();
        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "Sandbox".into(),
            tenant: TEST_DEMO_TENANT.into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_with_config(config));

        // Each command carries the params its handler reads before the guard runs.
        let commands = [
            (
                "breakpoint",
                json!({"cmd": "breakpoint", "file": "/tmp/Foo.al", "line": 3,
                       "objectType": 5, "objectId": 50000}),
            ),
            ("state", json!({"cmd": "state"})),
            ("stack", json!({"cmd": "stack"})),
            ("variables", json!({"cmd": "variables"})),
            ("expand", json!({"cmd": "expand", "path": "Rec"})),
            ("eval", json!({"cmd": "eval", "expr": "Rec"})),
            ("continue", json!({"cmd": "continue"})),
            ("step", json!({"cmd": "step", "stepType": "into"})),
            ("stop", json!({"cmd": "stop"})),
        ];

        let other = Declaration {
            tenant: Some("00000000-0000-0000-0000-000000000001".into()),
            purpose: None,
        };
        scope_declaration(other, async {
            for (name, params) in commands {
                let r = dispatch_debug(&ws, 1, &params).await;
                let Some(err) = r.error.as_ref() else {
                    panic!("{name} ran on a session declared for another tenant");
                };
                assert_eq!(
                    err.code,
                    error_codes::INVALID_PARAMS,
                    "{name}: {}",
                    err.message
                );
                assert!(
                    err.message.contains("does not match"),
                    "{name}: {}",
                    err.message
                );
                assert!(
                    err.message.contains(TEST_DEMO_TENANT),
                    "{name}: {}",
                    err.message
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn start_refuses_while_a_session_on_another_tenant_is_retained() {
        use al_bc::tenant_guard::{
            install_test_registry, scope_declaration, Declaration, TEST_DEMO_TENANT,
            TEST_UNSIGNED_TENANT,
        };
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        install_test_registry();
        let ws = Workspace::new();
        let retained = BcDebugConfig {
            environment_type: "Sandbox".into(),
            tenant: TEST_DEMO_TENANT.into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_with_config(retained));

        // Without the check, start stops at the token step ("No active
        // project"), so this test sends nothing either way.
        let params = json!({
            "cmd": "start",
            "tenant": TEST_UNSIGNED_TENANT,
            "environmentType": "Sandbox",
            "environmentName": "SANDBOX",
            "authentication": "AAD",
        });
        let declared = Declaration {
            tenant: Some(TEST_UNSIGNED_TENANT.into()),
            purpose: None,
        };
        let response = scope_declaration(declared, dispatch_debug(&ws, 1, &params)).await;
        assert_eq!(err_code(&response), error_codes::INVALID_PARAMS);
        let message = err_msg(&response);
        assert!(
            message.contains("This debug session is on tenant"),
            "{message}"
        );
        assert!(message.contains(TEST_DEMO_TENANT), "{message}");
        let slot = ws.debug_session.lock().await;
        let kept = slot
            .as_ref()
            .expect("the retained session must stay in the slot");
        assert_eq!(kept.config.tenant, TEST_DEMO_TENANT);
    }
}

#[cfg(test)]
mod serialization_helper_tests {
    use super::{serialize_each, serialized_response};
    use serde::Serialize;

    #[derive(Serialize)]
    struct Ok {
        a: i32,
    }

    // serde_json cannot serialize a map with non-string keys → forces an error
    // without relying on panics, so we can exercise the failure branch.
    #[derive(Serialize)]
    struct Bad {
        m: std::collections::HashMap<Vec<u8>, i32>,
    }

    fn bad() -> Bad {
        let mut m = std::collections::HashMap::new();
        m.insert(vec![1u8, 2], 3);
        Bad { m }
    }

    #[test]
    fn serialized_response_ok_has_result_no_error() {
        let r = serialized_response(7, &Ok { a: 1 }, "state");
        assert_eq!(r.id, 7);
        assert!(r.result.is_some());
        assert!(r.error.is_none());
    }

    #[test]
    fn serialized_response_failure_returns_error_not_null_result() {
        // JSON-RPC §5.1: exactly one of result/error must be present. A
        // serialization failure must produce an error, never a response with
        // both fields None.
        let r = serialized_response(9, &bad(), "state");
        assert_eq!(r.id, 9);
        assert!(r.result.is_none());
        let err = r.error.expect("must surface error, not null result");
        assert_eq!(err.code, al_protocol::jsonrpc::error_codes::INTERNAL_ERROR);
    }

    #[test]
    fn serialize_each_ok_collects_all() {
        let items = vec![Ok { a: 1 }, Ok { a: 2 }];
        let out = serialize_each(1, items, "breakpoint").expect("all serialize");
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn serialize_each_failure_returns_error_response_not_silent_drop() {
        // The old code used unwrap_or_default() (empty object) or
        // filter_map(...ok()) (silent drop). The helper must instead surface
        // an INTERNAL_ERROR so the client knows the response is incomplete.
        let items = vec![bad()];
        let err = serialize_each(3, items, "history").expect_err("must error");
        assert_eq!(err.id, 3);
        assert!(err.result.is_none());
        assert_eq!(
            err.error.expect("error present").code,
            al_protocol::jsonrpc::error_codes::INTERNAL_ERROR
        );
    }
}

#[cfg(test)]
mod review_a2_tests {
    use super::*;

    /// The daemon session gets each object's line shift from
    /// the file index. Codeunit 50100 is the second object of its file.
    #[test]
    fn line_shift_resolver_gives_the_second_object_its_shift() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Two.al");
        // Rows: 0 using, 1 blank, 2-4 table, 5 blank, 6-9 codeunit.
        let source = "using System;\n\ntable 50200 T\n{\n}\n\ncodeunit 50100 C\n{\n    x;\n}\n";
        std::fs::write(&path, source).unwrap();
        let workspace = Workspace::new();
        workspace.file_index.add_file(path, source.to_string());
        let resolve = line_shift_resolver(&workspace);
        let codeunit = al_dap::dap::native_dap::kind_to_object_type("codeunit");
        let table = al_dap::dap::native_dap::kind_to_object_type("table");
        // File row 8 is row 4 of the codeunit's own unit.
        assert_eq!(resolve(codeunit, 50100), -4);
        assert_eq!(resolve(table, 50200), 0);
        assert_eq!(resolve(codeunit, 50999), 0);
    }

    /// On a multi thread runtime a short project write is
    /// waited for without a thread sleep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_root_waits_for_a_short_project_write_on_a_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = std::sync::Arc::new(Workspace::new());
        crate::server::daemon::set_test_project_root(&workspace, dir.path());
        let holder_workspace = std::sync::Arc::clone(&workspace);
        let (locked, wait_locked) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = holder_workspace.project.blocking_write();
            locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
            drop(guard);
        });
        wait_locked.recv().unwrap();
        let root = project_root(&workspace);
        holder.join().unwrap();
        assert!(root.is_some());
    }

    /// BC answered StopDebugging with an error, so the session
    /// stays and a second `debug stop` reaches it.
    #[tokio::test]
    async fn a_refused_stop_keeps_the_session_for_a_retry() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_refusing_with_config(
            config,
            "server busy",
        ));

        for _ in 0..2 {
            let response = debug_stop(&ws, 1, &serde_json::json!({})).await;
            let message = response.error.expect("the stop failed").message;
            assert!(message.contains("server busy"), "{message}");
            assert!(message.contains("can be run again"), "{message}");
            assert!(ws.debug_session.lock().await.is_some());
        }
    }

    /// With the hub connection closed the session cannot send
    /// again, so it is removed and the message says why.
    #[tokio::test]
    async fn a_stop_on_a_closed_connection_removes_the_session() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_with_config(config));

        let response = debug_stop(&ws, 1, &serde_json::json!({})).await;
        let message = response.error.expect("the stop failed").message;
        assert!(
            message.contains("connection to Business Central is closed"),
            "{message}"
        );
        assert!(ws.debug_session.lock().await.is_none());
    }

    /// `debug stop --forget` removes a session Business Central refuses to
    /// stop, and the refused plain stop names that option.
    #[tokio::test]
    async fn forget_removes_a_session_whose_stop_is_refused() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_refusing_with_config(
            config,
            "server busy",
        ));

        let refused = debug_stop(&ws, 1, &serde_json::json!({})).await;
        let message = refused.error.expect("the plain stop failed").message;
        assert!(message.contains("debug stop --forget"), "{message}");

        let response = debug_stop(&ws, 2, &serde_json::json!({"forget": true})).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        assert_eq!(response.result.unwrap()["status"], "forgotten");
        assert!(ws.debug_session.lock().await.is_none());
    }

    /// `debug stop --forget` gives up on a hub that never answers after
    /// [`FORGET_STOP_TIMEOUT`].
    #[tokio::test]
    async fn forget_gives_up_on_a_stop_that_never_answers() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_silent_with_config(config));

        let started = std::time::Instant::now();
        let response = debug_stop(&ws, 1, &serde_json::json!({"forget": true})).await;
        let waited = started.elapsed();
        assert_eq!(response.result.unwrap()["status"], "forgotten");
        assert!(ws.debug_session.lock().await.is_none());
        assert!(
            waited >= FORGET_STOP_TIMEOUT && waited < std::time::Duration::from_secs(5),
            "{waited:?}"
        );
    }

    /// The daemon's shutdown sends StopDebugging for a session it still holds
    /// and drops the session whatever Business Central answers.
    #[tokio::test]
    async fn shutdown_stops_and_drops_the_debug_session() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_refusing_with_config(
            config,
            "server busy",
        ));
        stop_debug_session_on_shutdown(&ws).await;
        assert!(ws.debug_session.lock().await.is_none());
    }

    /// On a cloud tenant the registry lists, the shutdown runs outside any
    /// request, so the guard checks the session's own tenant and the stop is
    /// sent: the silent hub holds it until the timeout.
    #[tokio::test]
    async fn shutdown_sends_the_stop_for_a_listed_cloud_tenant() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "Sandbox".into(),
            environment_name: Some("SANDBOX".into()),
            tenant: al_bc::tenant_guard::install_test_registry().to_string(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_silent_with_config(config));

        let started = std::time::Instant::now();
        stop_debug_session_on_shutdown(&ws).await;
        let waited = started.elapsed();
        assert!(ws.debug_session.lock().await.is_none());
        assert!(
            waited >= FORGET_STOP_TIMEOUT,
            "the stop was not sent: {waited:?}"
        );
    }

    /// The shutdown stop waits at most [`FORGET_STOP_TIMEOUT`], for a hub that
    /// never answers and for a slot another request holds.
    #[tokio::test]
    async fn shutdown_stop_gives_up_after_the_timeout() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = std::sync::Arc::new(Workspace::new());
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        *ws.debug_session.lock().await = Some(NativeDebugSession::test_silent_with_config(config));

        let started = std::time::Instant::now();
        stop_debug_session_on_shutdown(&ws).await;
        let waited = started.elapsed();
        assert!(
            waited >= FORGET_STOP_TIMEOUT && waited < std::time::Duration::from_secs(5),
            "{waited:?}"
        );

        let held = ws.debug_session.clone().lock_owned().await;
        let started = std::time::Instant::now();
        stop_debug_session_on_shutdown(&ws).await;
        let waited = started.elapsed();
        drop(held);
        assert!(
            waited >= FORGET_STOP_TIMEOUT && waited < std::time::Duration::from_secs(5),
            "{waited:?}"
        );
    }

    /// A cloud session on a made up tenant the registry does not list.
    fn unlisted_cloud_config() -> al_dap::dap::bc_debug::BcDebugConfig {
        al_dap::dap::bc_debug::BcDebugConfig {
            environment_type: "Sandbox".into(),
            environment_name: Some("SANDBOX".into()),
            tenant: "5e4d3c2b-1a09-4f8e-9d7c-6b5a49382716".into(),
            ..al_dap::dap::bc_debug::BcDebugConfig::default()
        }
    }

    /// A bind pump that waits on a configurationDone Business Central does
    /// not answer holds the slot. `debug stop --forget` and the shutdown end
    /// the pump, so the stop is sent within their budget.
    #[tokio::test]
    async fn forget_and_shutdown_end_a_bind_pump_waiting_on_business_central() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;
        use std::time::Duration;

        for forget in [true, false] {
            let ws = Workspace::new();
            let config = BcDebugConfig {
                environment_type: "OnPrem".into(),
                ..BcDebugConfig::default()
            };
            let (session, sent) = NativeDebugSession::test_bind_stalled_with_config(config);
            let session_id = session.session_id().to_string();
            *ws.debug_session.lock().await = Some(session);
            spawn_bind_pump(ws.debug_session.clone(), session_id);
            let has = |target: &str| sent.lock().unwrap().iter().any(|t| t == target);
            let finished = tokio::time::timeout(Duration::from_secs(30), async {
                while !has("DebugAdapterConfigurationDone") {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if forget {
                    let response = debug_stop(&ws, 1, &serde_json::json!({"forget": true})).await;
                    assert_eq!(response.result.unwrap()["status"], "forgotten");
                } else {
                    stop_debug_session_on_shutdown(&ws).await;
                }
            })
            .await;
            assert!(
                finished.is_ok() && has("StopDebugging"),
                "forget {forget}: the stop waited on the bind pump, sent {:?}",
                sent.lock().unwrap()
            );
            let slot_empty = ws.debug_session.try_lock().map(|slot| slot.is_none());
            assert!(matches!(slot_empty, Ok(true)), "forget {forget}");
        }
    }

    /// `breakOnNext` and `sessionId` are refused by name, inline and with a
    /// named configuration, before any lookup or request.
    #[tokio::test]
    async fn start_refuses_the_fields_it_does_not_act_on() {
        let ws = Workspace::new();
        let requests = [
            (
                "breakOnNext",
                serde_json::json!({"environmentType": "OnPrem", "server": "http://localhost",
                                   "breakOnNext": "Background"}),
            ),
            (
                "sessionId",
                serde_json::json!({"environmentType": "OnPrem", "server": "http://localhost",
                                   "sessionId": 73}),
            ),
            (
                "sessionId",
                serde_json::json!({"config": "Named", "sessionId": 73}),
            ),
            (
                "breakOnNext",
                serde_json::json!({"config": "Named", "breakOnNext": "WebClient"}),
            ),
        ];
        for (field, params) in requests {
            let response = debug_start(&ws, 1, &params).await;
            let error = response.error.expect("refused");
            assert_eq!(
                error.code,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                "{params}"
            );
            assert!(
                error
                    .message
                    .contains(&format!("'{field}' is not supported")),
                "{params}: {}",
                error.message
            );
        }
    }

    /// A configuration that asks for an attach, a replay, a capture or another
    /// client only inside the launch file is refused by name, with the debug
    /// adapter as the way to start it. The retained session gets no request.
    #[tokio::test]
    async fn start_refuses_a_named_configuration_it_cannot_run() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        // The fields, what they ask for, and the request the error names.
        let cases = [
            (
                serde_json::json!({"request": "attach"}),
                "an attach",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "attach", "breakOnNext": "Background"}),
                "an attach",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "attach", "sessionId": 73}),
                "an attach",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "attach", "snapshot": "capture",
                                   "breakOnNext": "WebClient"}),
                "a snapshot capture",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "launch", "snapshotFileName": "a.zip"}),
                "a snapshot replay",
                "set to `launch`",
            ),
            (
                serde_json::json!({"request": "launch", "breakOnNext": "Background"}),
                "a Background session",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "launch", "sessionId": 73}),
                "session 73",
                "set to `attach`",
            ),
            (
                serde_json::json!({"request": "restart"}),
                "unsupported request type",
                "restart",
            ),
        ];
        for (fields, expected, route) in cases {
            let mut entry = serde_json::json!({
                "name": "Named", "type": "al", "environmentType": "OnPrem",
                "server": "http://localhost", "serverInstance": "BC",
                "authentication": "AAD",
            });
            entry
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".vscode")).unwrap();
            std::fs::write(
                dir.path().join(".vscode/launch.json"),
                serde_json::json!({"version": "0.2.0", "configurations": [entry]}).to_string(),
            )
            .unwrap();
            let ws = Workspace::new();
            crate::server::daemon::set_test_project_root(&ws, dir.path());
            let (session, sent) = NativeDebugSession::test_refusing_recorded_with_config(
                BcDebugConfig {
                    environment_type: "OnPrem".into(),
                    ..BcDebugConfig::default()
                },
                "x",
            );
            *ws.debug_session.lock().await = Some(session);

            // By name, and as the project's first configuration.
            for params in [
                serde_json::json!({"config": "Named", "accessToken": "t"}),
                serde_json::json!({"accessToken": "t"}),
            ] {
                let response = debug_start(&ws, 1, &params).await;
                let error = response.error.expect("refused");
                assert_eq!(
                    error.code,
                    al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                    "{fields}: {}",
                    error.message
                );
                for part in ["\"Named\"", expected, route] {
                    assert!(
                        error.message.contains(part),
                        "{fields}: no {part} in {}",
                        error.message
                    );
                }
            }
            assert!(sent.lock().unwrap().is_empty(), "{fields}");
            assert!(ws.debug_session.lock().await.is_some(), "{fields}");
        }
    }

    /// A launch runs, also one that names the Web client or no session id.
    #[test]
    fn a_launch_that_waits_for_the_web_client_is_accepted() {
        for config in [
            serde_json::json!({}),
            serde_json::json!({"request": "launch"}),
            serde_json::json!({"request": "launch", "breakOnNext": "WebClient"}),
            serde_json::json!({"request": "launch", "sessionId": -1}),
        ] {
            assert_eq!(check_start_mode(&config), Ok(()), "{config}");
        }
    }

    /// The web endpoint lookup does not follow a redirect to another host,
    /// where the token would go with it.
    #[tokio::test]
    async fn the_web_endpoint_client_does_not_follow_a_redirect() {
        use wiremock::matchers::any;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let elsewhere = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/steal", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let response = web_endpoint_client(false)
            .unwrap()
            .get(server.uri())
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 302);
        elsewhere.verify().await;
    }

    /// A `forget` that is not a boolean is refused, and no stop is sent.
    #[tokio::test]
    async fn a_forget_of_another_type_is_refused() {
        use al_dap::dap::bc_debug::BcDebugConfig;
        use al_dap::native_debug::NativeDebugSession;

        let ws = Workspace::new();
        let config = BcDebugConfig {
            environment_type: "OnPrem".into(),
            ..BcDebugConfig::default()
        };
        let (session, sent) = NativeDebugSession::test_refusing_recorded_with_config(config, "x");
        *ws.debug_session.lock().await = Some(session);
        let response = debug_stop(&ws, 1, &serde_json::json!({"forget": "yes"})).await;
        let error = response.error.expect("refused");
        assert_eq!(
            error.code,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS
        );
        assert!(error.message.contains("'forget'"), "{}", error.message);
        assert!(
            sent.lock().unwrap().is_empty(),
            "{:?}",
            sent.lock().unwrap()
        );
        assert!(ws.debug_session.lock().await.is_some());
    }

    /// `debug stop --forget` on a session whose tenant the guard refuses
    /// removes it and sends nothing to that tenant.
    #[tokio::test]
    async fn forget_on_an_unlisted_tenant_sends_no_request() {
        use al_dap::native_debug::NativeDebugSession;
        al_bc::tenant_guard::install_test_registry();
        let ws = Workspace::new();
        let (session, sent) =
            NativeDebugSession::test_refusing_recorded_with_config(unlisted_cloud_config(), "x");
        *ws.debug_session.lock().await = Some(session);

        let response = debug_stop(&ws, 1, &serde_json::json!({"forget": true})).await;
        assert_eq!(response.result.unwrap()["status"], "forgotten");
        assert!(ws.debug_session.lock().await.is_none());
        assert!(
            sent.lock().unwrap().is_empty(),
            "{:?}",
            sent.lock().unwrap()
        );
    }

    /// The purpose typed with `start` is kept in the session's configuration.
    /// Outside a request the launch configuration's purpose stays.
    #[tokio::test]
    async fn start_keeps_the_purpose_typed_with_it() {
        use al_bc::tenant_guard::{scope_declaration, Declaration, TEST_CUSTOMER_TENANT};
        let config = al_dap::dap::bc_debug::BcDebugConfig {
            tenant: TEST_CUSTOMER_TENANT.into(),
            tenant_purpose: Some("from launch.json".into()),
            ..al_dap::dap::bc_debug::BcDebugConfig::default()
        };
        let kept = scope_declaration(
            Declaration {
                tenant: Some(TEST_CUSTOMER_TENANT.into()),
                purpose: Some("Order 42 does not post".into()),
            },
            async { keep_declared_purpose(config.clone()) },
        )
        .await;
        assert_eq!(
            kept.tenant_purpose.as_deref(),
            Some("Order 42 does not post")
        );
        let outside = keep_declared_purpose(config);
        assert_eq!(outside.tenant_purpose.as_deref(), Some("from launch.json"));
    }

    /// A follow-up request on a customer tenant session types the tenant and
    /// no purpose: the purpose kept at `start` counts. The typed tenant must
    /// still be the session's.
    #[tokio::test]
    async fn a_follow_up_uses_the_purpose_kept_at_start() {
        use al_bc::tenant_guard::{scope_declaration, Declaration, TEST_CUSTOMER_TENANT};
        al_bc::tenant_guard::install_test_registry();
        let kept = al_dap::dap::bc_debug::BcDebugConfig {
            environment_type: "Sandbox".into(),
            tenant: TEST_CUSTOMER_TENANT.into(),
            tenant_purpose: Some("Order 42 does not post".into()),
            ..al_dap::dap::bc_debug::BcDebugConfig::default()
        };
        let without = al_dap::dap::bc_debug::BcDebugConfig {
            tenant_purpose: None,
            ..kept.clone()
        };
        let typed = |tenant: &str| Declaration {
            tenant: Some(tenant.to_string()),
            purpose: None,
        };
        let passes =
            scope_declaration(typed(TEST_CUSTOMER_TENANT), async { guard_retained(&kept) }).await;
        assert!(passes.is_ok(), "{passes:?}");
        let refused = scope_declaration(typed(TEST_CUSTOMER_TENANT), async {
            guard_retained(&without)
        })
        .await;
        assert!(refused.is_err());
        let other = scope_declaration(typed(al_bc::tenant_guard::TEST_DEMO_TENANT), async {
            guard_retained(&kept)
        })
        .await;
        assert!(other.is_err());
    }

    #[test]
    fn only_timeouts_and_server_errors_keep_a_failed_stop() {
        use al_dap::dap::DapError;
        assert!(stop_can_be_retried(&DapError::Timeout(
            std::time::Duration::from_secs(10)
        )));
        assert!(stop_can_be_retried(&DapError::ServerError("busy".into())));
        assert!(!stop_can_be_retried(&DapError::ConnectionFailed(
            "closed".into()
        )));
    }

    /// A request that overlaps a manifest refresh waits
    /// for the project lock instead of reporting no active project.
    #[test]
    fn resolve_debug_config_waits_for_a_short_project_write() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = std::sync::Arc::new(Workspace::new());
        crate::server::daemon::set_test_project_root(&workspace, dir.path());
        let holder_workspace = std::sync::Arc::clone(&workspace);
        let (locked, wait_locked) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = holder_workspace.project.blocking_write();
            locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
            drop(guard);
        });
        wait_locked.recv().unwrap();
        let result = resolve_debug_config(&workspace, &serde_json::json!({}));
        holder.join().unwrap();
        let error = result.expect_err("the temp project has no launch configuration");
        assert!(!error.contains("No active project"), "{error}");
    }
}
