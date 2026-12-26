//! Symbol download, authentication, and cache-clear dispatchers.

use super::super::rpc_error;
use super::{ERR_INITIALIZING, ERR_NO_PROJECT};
use crate::server::daemon::read_with_wait;
use al_protocol::jsonrpc::{error_codes, Response, RpcError};
use al_workspace::Workspace;
use std::path::PathBuf;

pub(in crate::server::daemon) async fn dispatch_clear_cache(id: u64) -> Response {
    let cache_dir = al_types::cache_root_or_tmp().join("index");
    clear_cache_dir(id, cache_dir).await
}

async fn clear_cache_dir(id: u64, cache_dir: PathBuf) -> Response {
    // Use tokio::fs to keep the daemon dispatch task on its async runtime
    // instead of parking the worker on synchronous std::fs. On a large index
    // this can involve many MB of
    // file handles; doing it synchronously held the worker thread for
    // the duration and starved other dispatch handlers.
    let existed = match tokio::fs::try_exists(&cache_dir).await {
        Ok(existed) => existed,
        Err(error) => {
            tracing::error!(
                path = %cache_dir.display(),
                error = %error,
                "clearCache: could not inspect index directory"
            );
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!(
                        "Could not inspect cache directory {}: {error}",
                        cache_dir.display()
                    ),
                }),
                ..Default::default()
            };
        }
    };
    let mut deleted = false;
    if existed {
        if let Err(error) = tokio::fs::remove_dir_all(&cache_dir).await {
            tracing::warn!(
                path = %cache_dir.display(),
                error = %error,
                "clearCache: failed to remove index dir"
            );
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: format!(
                        "Could not remove cache directory {}: {error}",
                        cache_dir.display()
                    ),
                }),
                ..Default::default()
            };
        }
        deleted = true;
    }

    Response {
        id,
        result: Some(serde_json::json!({
            "deleted": deleted,
            "existed": existed,
            "path": cache_dir.display().to_string(),
            "error": null,
        })),
        error: None,
        ..Default::default()
    }
}

pub(in crate::server::daemon) async fn dispatch_authenticate(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    // Both selectors are checked before any sign-in state is read. A blank or
    // mistyped `tenant` is refused instead of read as "every tenant", and a
    // command other than the three documented ones is refused instead of
    // starting a sign-in.
    let cmd = match params.get("cmd") {
        None => "login",
        Some(serde_json::Value::String(cmd))
            if matches!(cmd.as_str(), "login" | "status" | "clear") =>
        {
            cmd.as_str()
        }
        Some(_) => {
            return rpc_error(
                id,
                error_codes::INVALID_PARAMS,
                "'cmd' must be login, status or clear when supplied",
            )
        }
    };
    let filter = match crate::server::daemon::optional_non_empty_string(params, "tenant") {
        Ok(filter) => filter,
        Err(message) => return rpc_error(id, error_codes::INVALID_PARAMS, &message),
    };

    match cmd {
        "status" => {
            // An optional `tenant` names one tenant. The match ignores case. A
            // tenant the project does not configure gets one unconfigured entry.
            let tenants = get_project_tenants(workspace).await;
            let selected: Vec<String> = match filter {
                Some(wanted) => tenants
                    .into_iter()
                    .filter(|t| t.eq_ignore_ascii_case(wanted))
                    .collect(),
                None => tenants,
            };
            let mut statuses = Vec::new();
            for tenant in &selected {
                // Same settings as the login arm, so status reports a token only
                // when the token flow would use it. A settings error means login
                // refuses this tenant, so status reports it unauthenticated.
                let settings = match workspace.project.try_read() {
                    Ok(guard) => guard.as_ref().map_or_else(
                        || Ok(al_symbols::oauth::AuthSettings::default()),
                        |p| {
                            al_symbols::oauth::AuthSettings::for_tenant(
                                Some(&p.root),
                                &p.server_configs,
                                tenant,
                            )
                        },
                    ),
                    Err(_) => Ok(al_symbols::oauth::AuthSettings::default()),
                };
                let expiry = settings
                    .ok()
                    .and_then(|s| al_symbols::oauth::cached_token_expiry_for(tenant, &s));
                match expiry {
                    Some(expires_at) => {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        statuses.push(serde_json::json!({
                            "tenant": tenant,
                            "configured": true,
                            "authenticated": expires_at > now + 60,
                            "expiresAt": expires_at,
                            "expired": expires_at <= now + 60,
                        }));
                    }
                    None => {
                        statuses.push(serde_json::json!({
                            "tenant": tenant,
                            "configured": true,
                            "authenticated": false,
                        }));
                    }
                }
            }
            if let (Some(wanted), true) = (filter, selected.is_empty()) {
                statuses.push(serde_json::json!({
                    "tenant": wanted,
                    "authenticated": false,
                    "configured": false,
                }));
            }
            Response {
                id,
                result: Some(serde_json::json!({ "tenants": statuses })),
                error: None,
                ..Default::default()
            }
        }
        "clear" => {
            // With no `tenant`, every tenant the project lists is cleared.
            let tenants = get_project_tenants(workspace).await;
            let tenant_filter = filter;
            let mut cleared = 0;
            let mut matched = false;
            for tenant in &tenants {
                if let Some(filter) = tenant_filter {
                    if !tenant.eq_ignore_ascii_case(filter) {
                        continue;
                    }
                }
                matched = true;
                // Clears both the OS keyring entry and any legacy plaintext file.
                if al_symbols::oauth::invalidate_cached_token(tenant) {
                    cleared += 1;
                }
            }
            // A token for a tenant the project no longer lists can still be cleared.
            if let (Some(filter), false) = (tenant_filter, matched) {
                if al_symbols::oauth::invalidate_cached_token(filter) {
                    cleared += 1;
                }
            }
            Response {
                id,
                result: Some(serde_json::json!({ "cleared": cleared })),
                error: None,
                ..Default::default()
            }
        }
        _ => {
            let Some(requested) = filter else {
                return Response {
                    id,
                    result: None,
                    error: Some(RpcError {
                        code: error_codes::INVALID_PARAMS,
                        message: al_bc::tenant_guard::no_typed_tenant().0,
                    }),
                    ..Default::default()
                };
            };

            let (tenant, purpose) = match launch_tenant_for(workspace, requested).await {
                Ok(found) => found,
                Err(message) => {
                    return Response {
                        id,
                        result: None,
                        error: Some(RpcError {
                            code: error_codes::INVALID_PARAMS,
                            message,
                        }),
                        ..Default::default()
                    };
                }
            };
            if let Err(refusal) = al_bc::tenant_guard::guard_cloud_connection(
                Some(tenant.as_str()),
                purpose.as_deref(),
            ) {
                return Response {
                    id,
                    result: None,
                    error: Some(RpcError {
                        code: error_codes::INVALID_PARAMS,
                        message: refusal.0,
                    }),
                    ..Default::default()
                };
            }

            let client = reqwest::Client::new();
            // SAFETY (concurrency): `std::sync::Mutex` is correct here only
            // because the callback below is synchronous — it locks, pushes,
            // drops, and the await on `acquire_token` happens around the
            // callback, not inside it. If `acquire_token` is ever refactored
            // to invoke the callback from a spawned task or across an await
            // point, switch this to `tokio::sync::Mutex` (and make the
            // callback itself async).
            let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let msgs_clone = messages.clone();

            let settings = match workspace.project.try_read() {
                Ok(guard) => guard
                    .as_ref()
                    .map(|p| {
                        al_symbols::oauth::AuthSettings::for_tenant(
                            Some(&p.root),
                            &p.server_configs,
                            &tenant,
                        )
                    })
                    .unwrap_or_else(|| Ok(Default::default())),
                Err(_) => Ok(Default::default()),
            };
            let settings = match settings {
                Ok(s) => s,
                Err(e) => {
                    return Response {
                        id,
                        result: None,
                        error: Some(RpcError {
                            code: error_codes::INVALID_PARAMS,
                            message: format!("Invalid entraIdAuthentication: {e}"),
                        }),
                        ..Default::default()
                    };
                }
            };

            match al_symbols::oauth::acquire_token_with_settings(
                &client,
                &tenant,
                &settings,
                daemon_sign_in_mode(),
                sign_in_sink(msgs_clone),
            )
            .await
            {
                Ok(_token) => {
                    let msgs = match messages.lock() {
                        Ok(messages) => messages,
                        Err(_) => {
                            return Response {
                                id,
                                result: None,
                                error: Some(RpcError {
                                    code: error_codes::INTERNAL_ERROR,
                                    message: "Authentication progress state became unavailable"
                                        .to_string(),
                                }),
                                ..Default::default()
                            };
                        }
                    };
                    Response {
                        id,
                        result: Some(serde_json::json!({
                            "status": "authenticated",
                            "tenant": tenant,
                            "messages": *msgs,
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
                        message: sign_in_failure(&e),
                    }),
                    ..Default::default()
                },
            }
        }
    }
}

/// A daemon answers once, after sign-in. Only a terminal can show a code
/// while it is still useful. The CLI closes its startup pipe before dispatch.
fn daemon_sign_in_mode() -> al_symbols::oauth::SignInMode {
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        al_symbols::oauth::SignInMode::Auto
    } else {
        al_symbols::oauth::SignInMode::CachedOnly
    }
}

pub(in crate::server::daemon) fn sign_in_failure(error: &al_symbols::oauth::OAuthError) -> String {
    let reason = error.log_text();
    // A cache-only request can also come from a daemon attached to a terminal.
    if matches!(error, al_symbols::oauth::OAuthError::SignInRequired)
        || daemon_sign_in_mode() == al_symbols::oauth::SignInMode::CachedOnly
    {
        format!("Authentication failed: {reason}. Run al-explorer authenticate login --ask-tenant in a terminal, then retry.")
    } else {
        format!("Authentication failed: {reason}")
    }
}

/// Where a sign-in message goes: the response's `messages` and stderr, the
/// interactive channels. The log notes only that one was sent, because the
/// text can hold a device code or a sign-in URL.
fn sign_in_sink(messages: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> impl Fn(&str) {
    move |msg| {
        if let Ok(mut guard) = messages.lock() {
            guard.push(msg.to_string());
        }
        announce_sign_in(msg);
    }
}

/// A sign-in message on stderr when stderr is a terminal, with a note in the
/// log that names no text. A daemon started by the CLI has its stderr on a
/// pipe the CLI closes after startup, and a daemon started another way can
/// have it on a file, so without a terminal the text is not written.
pub(in crate::server::daemon) fn announce_sign_in(msg: &str) {
    use std::io::IsTerminal;
    let stderr = std::io::stderr();
    let terminal = stderr.is_terminal();
    announce_sign_in_to(&mut stderr.lock(), terminal, msg);
}

fn announce_sign_in_to(out: &mut impl std::io::Write, terminal: bool, msg: &str) {
    if terminal {
        al_symbols::oauth::log_sign_in_message(msg);
        al_symbols::oauth::announce_to(out, msg);
    } else {
        tracing::info!(
            bytes = msg.len(),
            "a sign-in message was not written to stderr, which is not a terminal"
        );
    }
}

pub(in crate::server::daemon) async fn get_project_tenants(workspace: &Workspace) -> Vec<String> {
    let mut tenants = Vec::new();
    if let Ok(guard) = read_with_wait(&workspace.project).await {
        if let Some(project) = guard.as_ref() {
            for cfg in &project.server_configs {
                if let Some(t) = &cfg.tenant {
                    if !t.is_empty() && !tenants.contains(t) {
                        tenants.push(t.clone());
                    }
                }
            }
        }
    }
    tenants
}
use crate::server::workspace::{
    next_transitive_dependencies, read_manifests, MAX_TRANSITIVE_DEPENDENCY_DEPTH,
};

/// A server-download failure the caller counts: `status` is what `failed` in the
/// response sums, so an entry with only an `error` key would exit 0.
fn server_failure(message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "name": "launch configuration", "status": "error", "error": message.into() })
}

/// The configured tenant that `requested` names, ignoring case, with its
/// purpose. The error says whether the project has no launch configuration,
/// none with a tenant, or only ones for another tenant.
async fn launch_tenant_for(
    workspace: &Workspace,
    requested: &str,
) -> Result<(String, Option<String>), String> {
    let guard = workspace.project.read().await;
    let configs = guard
        .as_ref()
        .map(|project| project.server_configs.as_slice())
        .unwrap_or_default();
    if configs.is_empty() {
        return Err(al_bc::launch::NO_LAUNCH_CONFIGURATION.to_string());
    }
    let named: Vec<(&str, &al_bc::launch::BcServerConfig)> = configs
        .iter()
        .filter_map(|cfg| Some((cfg.tenant.as_deref()?, cfg)))
        .collect();
    if named.is_empty() {
        return Err(al_bc::tenant_guard::no_configured_tenant().0);
    }
    named
        .into_iter()
        .find(|(tenant, _)| tenant.eq_ignore_ascii_case(requested))
        .map(|(tenant, cfg)| {
            let purpose = al_project::trust::BcTarget::from_launch(cfg).tenant_purpose;
            (tenant.to_string(), purpose)
        })
        .ok_or_else(|| format!("no launch configuration in this project names tenant {requested}"))
}

/// The insecure-TLS flag a download may use. The launch file's flag counts only
/// when the credential check allows it, which it never does for a cloud tenant.
pub(crate) fn effective_insecure_tls(
    cfg: &al_bc::launch::BcServerConfig,
    authorization: &al_project::trust::CredentialAuthorization,
) -> bool {
    cfg.accept_invalid_certs && authorization.may_accept_invalid_certs
}

/// Download one wave of dependencies, returning a per-dependency result entry.
///
/// Extracted so the dispatcher can run it repeatedly: after each wave the
/// freshly downloaded `.app` manifests are inspected for their own
/// dependencies (`NavxManifest.dependencies`), which Microsoft's extension
/// resolves recursively and this daemon previously never fetched.
async fn download_dependency_wave(
    workspace: &Workspace,
    source: &str,
    deps: &[al_symbols::nuget::AppDependency],
    dest: &std::path::Path,
    project_configs: &[al_bc::launch::BcServerConfig],
    requested_config: Option<&str>,
) -> Vec<serde_json::Value> {
    if source == "server" {
        if project_configs.is_empty() {
            return vec![server_failure(al_bc::launch::NO_LAUNCH_CONFIGURATION)];
        }
        // `requested_config` names one of the project's launch configurations.
        // With no name the first entry is used, and the caller reports which
        // one, so a project listing Sandbox and Production never downloads
        // from one of them silently.
        let cfg = match al_bc::launch::pick_config(project_configs, requested_config) {
            Ok(cfg) => cfg,
            Err(error) => return vec![server_failure(error)],
        };
        // The launch configuration ships in the repository, and the download
        // presents the user's Business Central credential to whatever server
        // it names.
        let authorization =
            match crate::server::daemon::debug_dispatch::authorize_launch_target(workspace, cfg) {
                Ok(authorization) => authorization,
                Err(error) => return vec![server_failure(error)],
            };
        let auth = match cfg.authentication {
            al_bc::launch::AuthMethod::Windows => al_symbols::bc_server::AuthMethod::Windows,
            al_bc::launch::AuthMethod::UserPassword => {
                al_symbols::bc_server::AuthMethod::UserPassword
            }
            al_bc::launch::AuthMethod::AAD => al_symbols::bc_server::AuthMethod::AAD,
        };
        let client = match al_symbols::bc_server::BcServerClient::new(
            auth,
            cfg.tenant.clone(),
            std::sync::Arc::new(announce_sign_in),
            effective_insecure_tls(cfg, &authorization),
        ) {
            Ok(c) => c,
            Err(e) => return vec![server_failure(e.to_string())],
        };
        let root = workspace
            .project
            .try_read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|p| p.root.clone()));
        let client =
            match al_symbols::oauth::AuthSettings::for_launch(root.as_deref(), &cfg.debug_args) {
                Ok(settings) => client
                    .with_auth_settings(settings)
                    .with_sign_in_mode(daemon_sign_in_mode()),
                Err(e) => return vec![server_failure(e.to_string())],
            };
        // A dependency with no dev-packages URL is a failure, not a skip:
        // dropping it printed "0 failed" for a cloud launch.json with no
        // `tenant` (publish-symbols-02).
        let mut unresolved: Vec<serde_json::Value> = Vec::new();
        let mut url_deps: Vec<(String, al_symbols::nuget::AppDependency)> = Vec::new();
        for dep in deps {
            match cfg.dev_packages_url(dep) {
                Some(url) => url_deps.push((url, dep.clone())),
                None => unresolved.push(serde_json::json!({
                    "name": dep.name,
                    "status": "error",
                    "error": match cfg.environment_type {
                        al_bc::launch::EnvironmentType::OnPrem => {
                            "the launch configuration cannot construct a BC dev-packages URL"
                                .to_string()
                        }
                        _ => cfg.cloud_base_url().err().unwrap_or_else(|| {
                            "the launch configuration has no environmentName".to_string()
                        }),
                    },
                })),
            }
        }
        let bc_results = client.download_all(&url_deps, dest).await;
        unresolved
            .into_iter()
            .chain(bc_results.into_iter().zip(url_deps.iter()).map(
                |(r, (_url, sym_dep))| match r {
                    Ok(path) => serde_json::json!({
                        "name": sym_dep.name,
                        "status": "ok",
                        "path": path.display().to_string(),
                    }),
                    Err(e) => serde_json::json!({
                        "name": sym_dep.name,
                        "status": "error",
                        "error": match e {
                            al_symbols::bc_server::BcServerError::OAuth(error) => sign_in_failure(&error),
                            other => other.to_string(),
                        },
                    }),
                },
            ))
            .collect()
    } else {
        // honor al.nugetFeeds / al.useOnlyCustomFeeds /
        // al.symbolsCountryRegion on the daemon path too.
        let (nuget_feeds, country) = {
            let cfg = workspace.config.read().await;
            (
                crate::server::workspace::map_nuget_feeds(
                    &crate::server::workspace::effective_nuget_feeds(&cfg),
                ),
                cfg.symbols_country_region.clone(),
            )
        };
        let client = match al_symbols::nuget::NuGetClient::new(nuget_feeds) {
            Ok(client) => client.with_country(country),
            Err(error) => {
                return vec![serde_json::json!({
                    "status": "error",
                    "error": format!("could not initialize NuGet client: {error}"),
                })];
            }
        };
        let nuget_results = client.download_all(deps, dest).await;
        nuget_results
            .into_iter()
            .enumerate()
            .map(|(i, r)| match r {
                Ok(path) => serde_json::json!({
                    "name": deps[i].name,
                    "status": "ok",
                    "path": path.display().to_string(),
                }),
                Err(e) => serde_json::json!({
                    "name": deps[i].name,
                    "status": "error",
                    "error": e.to_string(),
                }),
            })
            .collect()
    }
}

/// Tell the caller which NuGet failures need the BC server route.
///
/// The NuGet feeds hold Microsoft and published AppSource apps. An app that only
/// exists in a tenant (a per-tenant extension) is a 404 there. Standard route
/// checked: Microsoft's client does the same split, feeds first
/// (`NuGetPackageDownloader.cs`) and the server `dev/packages` route for the
/// rest (`PackagesApiClient.cs`). A retry on the server inside one run was not
/// added, because it would send the user's BC credential to a server they did
/// not name on the command line. The hint names the dependencies instead.
fn server_route_hint(source: &str, results: &[serde_json::Value]) -> Option<String> {
    if source != "nuget" {
        return None;
    }
    let names: Vec<&str> = results
        .iter()
        .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("error"))
        .filter(|r| {
            r.get("error")
                .and_then(|v| v.as_str())
                .is_some_and(|e| e.contains("404"))
        })
        .filter_map(|r| r.get("name").and_then(|v| v.as_str()))
        .collect();
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "Not found on the NuGet feeds: {}. Apps published only to a tenant are not on NuGet. \
         Download them with --source server and a cloud or on-premises launch.json configuration.",
        names.join(", ")
    ))
}

pub(in crate::server::daemon) async fn dispatch_download_symbols(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let source = match params.get("source") {
        None => "nuget",
        Some(value) => {
            let Some(source) = value.as_str() else {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'source' must be 'nuget' or 'server'",
                );
            };
            if !matches!(source, "nuget" | "server") {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    &format!("invalid symbol source '{source}'; expected 'nuget' or 'server'"),
                );
            }
            source
        }
    };

    let requested_config = match params.get("config") {
        None => None,
        Some(value) => match value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => Some(name.to_string()),
            None => {
                return rpc_error(
                    id,
                    error_codes::INVALID_PARAMS,
                    "'config' must be a non-empty string when supplied",
                );
            }
        },
    };

    // Copy out what the download needs and release the project read guard
    // here. It used to live to the end of the function (a `let _ = project;`
    // does not drop anything), and the function takes `project.write()` once
    // a package has been downloaded, so every successful download waited on
    // its own guard forever and the caller never got a response.
    let (project_root, all_deps, dest, project_configs, configured_packages) = {
        let project = match read_with_wait(&workspace.project).await {
            Ok(guard) => guard,
            Err(_) => {
                return Response {
                    id,
                    result: None,
                    error: Some(RpcError {
                        code: error_codes::INTERNAL_ERROR,
                        message: ERR_INITIALIZING.to_string(),
                    }),
                    ..Default::default()
                };
            }
        };
        let Some(project) = project.as_ref() else {
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message: ERR_NO_PROJECT.to_string(),
                }),
                ..Default::default()
            };
        };
        (
            project.root.clone(),
            project.all_dependencies(),
            project.packages_dir.clone(),
            project.server_configs.clone(),
            project.packages.clone(),
        )
    };

    if let Some(refusal) =
        crate::server::workspace::refuse_symbol_download_into(&project_root, &dest)
    {
        return rpc_error(id, error_codes::INVALID_PARAMS, &refusal);
    }

    if all_deps.is_empty() {
        return Response {
            id,
            result: Some(serde_json::json!({
                "status": "no dependencies",
                "downloaded": 0,
                "failed": 0,
                // Echo the requested source so the CLI doesn't mis-report the
                // default ("nuget") when there was simply nothing to download.
                "source": source,
                "results": [],
            })),
            error: None,
            ..Default::default()
        };
    }

    // Named in the result so the caller always knows which BC environment the
    // packages came from, whether or not it asked for one.
    let chosen_config = (source == "server")
        .then(|| {
            al_bc::launch::pick_config(&project_configs, requested_config.as_deref())
                .ok()
                .map(|config| config.name.clone())
        })
        .flatten();

    // The NuGet route requests the core Microsoft apps at the version the
    // tenant runs when a tenant is known, instead of the version in app.json.
    let mut all_deps = all_deps;
    let mut aligned: Vec<String> = Vec::new();
    let mut environment_version: Option<String> = None;
    let version_text = if source == "nuget" {
        match super::nuget_release::lookup(
            workspace,
            &project_configs,
            requested_config.as_deref(),
            params,
        )
        .await
        {
            Ok(super::nuget_release::Lookup::Environment { version, config }) => {
                aligned = super::nuget_release::align_to_environment(&mut all_deps, &version);
                let text = if aligned.is_empty() {
                    format!(
                        "Environment {config} runs BaseApp {version}. app.json already asks for that release or a newer one, so its versions are used."
                    )
                } else {
                    format!(
                        "Environment {config} runs BaseApp {version}. Requested {} at {version} and System at {} (app.json had a lower version).",
                        aligned
                            .iter()
                            .filter(|name| name.as_str() != "System")
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                        super::nuget_release::release_line(&version),
                    )
                };
                environment_version = Some(version);
                text
            }
            Ok(super::nuget_release::Lookup::Skipped(why)) => {
                format!("Using the versions in app.json: {why}.")
            }
            Err(error) => format!(
                "Using the versions in app.json: the environment version is not available ({error})."
            ),
        }
    } else {
        "Server source: the environment serves its own versions.".to_string()
    };

    // don't re-download dependencies already satisfied in
    // package cache. The resolver fetched app.json MINIMUM versions — pulling
    // OLDER duplicates of Microsoft/vendor apps next to the installed newer
    // ones (polluting the package folder) and failing outright on vendor
    // apps that aren't on the public feeds even though their .app was
    // sitting right there.
    let mut skipped: Vec<serde_json::Value> = Vec::new();
    let all_deps: Vec<al_symbols::nuget::AppDependency> = all_deps
        .into_iter()
        .filter(
            |dep| match find_satisfied_package(&configured_packages, dep) {
                Some(existing) => {
                    skipped.push(serde_json::json!({
                        "name": dep.name,
                        "status": "skipped",
                        "path": existing,
                        "note": "already present in a configured symbol folder",
                    }));
                    false
                }
                None => true,
            },
        )
        .collect();

    let result: Vec<serde_json::Value> = {
        // Resolve the transitive closure: each wave's downloaded packages are
        // inspected for their own manifest dependencies, bounded by a visited
        // set and a depth cap.
        let mut visited: std::collections::HashSet<String> = all_deps
            .iter()
            .map(|dependency| dependency.id.to_lowercase())
            .collect();
        let mut queue = all_deps.clone();
        let mut entries: Vec<serde_json::Value> = Vec::new();
        for wave in 0..=MAX_TRANSITIVE_DEPENDENCY_DEPTH {
            if queue.is_empty() {
                break;
            }
            let mut round = download_dependency_wave(
                workspace,
                source,
                &queue,
                &dest,
                &project_configs,
                requested_config.as_deref(),
            )
            .await;
            // The feed may not hold the environment's exact build yet. Retry
            // those dependencies on the environment's release line.
            if wave == 0 && !aligned.is_empty() {
                if let Some(environment) = environment_version.as_deref() {
                    let retry: Vec<al_symbols::nuget::AppDependency> = queue
                        .iter()
                        .filter(|dep| aligned.contains(&dep.name))
                        .filter(|dep| {
                            round.iter().any(|entry| {
                                entry.get("name").and_then(|v| v.as_str()) == Some(&dep.name)
                                    && entry.get("status").and_then(|v| v.as_str()) == Some("error")
                            })
                        })
                        .cloned()
                        .collect();
                    if !retry.is_empty() {
                        let retry = super::nuget_release::on_release_line(&retry, environment);
                        let again = download_dependency_wave(
                            workspace,
                            source,
                            &retry,
                            &dest,
                            &project_configs,
                            requested_config.as_deref(),
                        )
                        .await;
                        round.retain(|entry| {
                            !retry.iter().any(|dep| {
                                entry.get("name").and_then(|v| v.as_str()) == Some(&dep.name)
                            })
                        });
                        round.extend(again);
                    }
                }
            }
            let downloaded: Vec<std::path::PathBuf> = round
                .iter()
                .filter(|entry| entry.get("status").and_then(|v| v.as_str()) == Some("ok"))
                .filter_map(|entry| entry.get("path").and_then(|v| v.as_str()))
                .map(std::path::PathBuf::from)
                .collect();
            entries.extend(round);
            if downloaded.is_empty() {
                break;
            }
            if wave == MAX_TRANSITIVE_DEPENDENCY_DEPTH {
                tracing::warn!(
                    depth = MAX_TRANSITIVE_DEPENDENCY_DEPTH,
                    "Transitive dependency resolution stopped at the depth cap"
                );
                break;
            }
            let downloaded_manifests = read_manifests(&downloaded);
            let mut available_paths = configured_packages.clone();
            available_paths.extend(entries.iter().filter_map(|entry| {
                entry
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(std::path::PathBuf::from)
            }));
            let available = read_manifests(&available_paths);
            queue = next_transitive_dependencies(&downloaded_manifests, &available, &mut visited);
        }
        entries
    };

    let mut result = result;
    if source == "nuget" {
        let upgrades = crate::server::workspace::add_source_to_present_packages(
            workspace,
            &project_root,
            &configured_packages,
            &dest,
        )
        .await;
        for upgrade in upgrades {
            let path = upgrade.path.display().to_string();
            skipped.retain(|entry| entry["path"].as_str() != Some(&path));
            match upgrade.result {
                Ok(()) => result.push(serde_json::json!({
                    "name": upgrade.name,
                    "status": "ok",
                    "path": path,
                    "note": "the same build, now with AL source",
                })),
                Err(reason) => skipped.push(serde_json::json!({
                    "name": upgrade.name,
                    "status": "skipped",
                    "path": path,
                    "note": format!("already present without AL source: {reason}"),
                })),
            }
        }
    }
    let skipped_count = skipped.len();
    // Skipped entries lead the list so users see what was already covered.
    skipped.append(&mut result);
    let result = skipped;

    let success = result
        .iter()
        .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("ok"))
        .count();
    let failed = result
        .iter()
        .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("error"))
        .count();

    // Index the downloaded packages and record the package folders as loaded.
    // See `publish_downloaded_packages`.
    let loaded = match publish_downloaded_packages(workspace, &result).await {
        Ok(count) => count,
        Err(message) => {
            return Response {
                id,
                result: None,
                error: Some(RpcError {
                    code: error_codes::INTERNAL_ERROR,
                    message,
                }),
                ..Default::default()
            };
        }
    };

    Response {
        id,
        result: Some(serde_json::json!({
            "source": source,
            "config": chosen_config,
            "downloaded": success,
            "failed": failed,
            "skipped": skipped_count,
            "loaded_into_index": loaded,
            "hint": server_route_hint(source, &result),
            "versionChoice": {
                "source": if environment_version.is_some() { "tenant" } else { "app.json" },
                "environmentVersion": environment_version,
                "message": version_text,
            },
            "results": result,
        })),
        error: None,
        ..Default::default()
    }
}
fn find_satisfied_package(
    package_paths: &[std::path::PathBuf],
    dep: &al_symbols::nuget::AppDependency,
) -> Option<String> {
    for path in package_paths {
        if let Ok(manifest) = al_symbols::app_reader::read_app_manifest_file(path) {
            if manifest.app_id.eq_ignore_ascii_case(&dep.id)
                && al_symbols::model::version_at_least(&manifest.version, &dep.version)
            {
                return Some(path.display().to_string());
            }
        }
    }
    None
}

/// Loads the downloaded packages into the live index and re-lists the package
/// folders. The `Err` text is the message the download response carries.
///
/// Afterwards the index matches the package folders. The next request skips
/// the folder reload, so the batch is not loaded a second time.
pub(in crate::server::daemon) async fn publish_downloaded_packages(
    workspace: &Workspace,
    result: &[serde_json::Value],
) -> Result<usize, String> {
    let success = result
        .iter()
        .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("ok"))
        .count();
    // Refresh the workspace symbol indexes so the freshly-downloaded packages
    // become visible to hover/completion/definition without requiring a daemon
    // restart. Mirrors the LSP-side `download_symbols_command` reload sequence
    // in `crate::server::workspace::download_symbols_command`.
    let loaded = refresh_workspace_after_download(workspace, result)
        .map_err(|error| format!("Downloaded symbol package batch was not indexed: {error}"))?;
    if success == 0 {
        return Ok(loaded);
    }
    let config = workspace.config.read().await.clone();
    if let Some(project) = workspace.project.write().await.as_mut() {
        if let Err(error) = project.apply_symbol_settings(&config) {
            return Err(format!(
                "Downloaded packages were indexed, but configured package folders could not be refreshed: {error}"
            ));
        }
    }
    workspace.mark_package_generation_changed();
    workspace.mark_generation_changed();
    // A package copied in during the index step above is covered by this
    // stamp but not indexed. It loads when the folders next change.
    al_workspace::record_package_folders_stamp(workspace).await;
    Ok(loaded)
}

fn refresh_workspace_after_download(
    workspace: &Workspace,
    result: &[serde_json::Value],
) -> Result<usize, String> {
    let downloaded_paths: Vec<std::path::PathBuf> = result
        .iter()
        .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("ok"))
        .filter_map(|r| {
            r.get("path")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
        })
        .collect();
    if downloaded_paths.is_empty() {
        return Ok(0);
    }
    // Refuse to mutate the live symbol index when its paired package
    // inventory is inaccessible. Holding this guard through the atomic package
    // load also prevents a successful symbol update from being published
    // without the matching inventory update.
    let mut package_info = workspace
        .package_info
        .write()
        .map_err(|_| "package inventory lock is poisoned".to_string())?;
    let cache = al_symbols::cache::SymbolCache::default_location();
    let load = || {
        workspace
            .symbols
            .load_packages_cached(&downloaded_paths, &cache)
    };
    let loaded = crate::server::daemon::blocking(load).map_err(|error| error.to_string())?;
    workspace.symbols.load_runtime_enums();
    for package in &loaded {
        package_info.retain(|existing| {
            !(existing.name.eq_ignore_ascii_case(&package.name)
                && existing.publisher.eq_ignore_ascii_case(&package.publisher))
        });
        package_info.push(al_workspace::PackageInfo::from(package));
    }
    drop(package_info);
    workspace
        .package_load_failures
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|failure| !downloaded_paths.contains(&failure.path));
    workspace.invalidate_insight_graph();
    Ok(loaded.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_bc::tenant_guard::{scope_declaration, Declaration, TEST_DEMO_TENANT};
    use al_workspace::Workspace;

    // fixture source: audit run publish-symbols/nuget-run.json (Sandbox project,
    // `download-symbols --source nuget --json`), the first failed row.
    fn recorded_nuget_404() -> serde_json::Value {
        serde_json::json!({
            "name": "Carrier Integration Core",
            "status": "error",
            "error": "HTTP request failed: HTTP status client error (404 Not Found) for url (https://dynamicssmb2.pkgs.visualstudio.com/571e802d-b44b-45fc-bd41-4cfddec73b44/_packaging/9c5cd71f-8d45-40bf-8fde-4ac4d924365a/nuget/v3/flat2/advaniauk.carrierintegrationcore.symbols.1bb27b84-65fb-49f8-a7a7-bd33f8e8e86f/index.json)"
        })
    }

    #[test]
    fn a_nuget_404_points_at_the_server_route() {
        let ok = serde_json::json!({"name": "System", "status": "ok", "path": "a.app"});
        let hint = server_route_hint("nuget", &[ok, recorded_nuget_404()]).expect("hint");
        assert!(hint.contains("Carrier Integration Core"), "{hint}");
        assert!(!hint.contains("System"), "{hint}");
        assert!(hint.contains("--source server"), "{hint}");
    }

    #[test]
    fn no_hint_for_the_server_source_or_without_a_404() {
        assert!(server_route_hint("server", &[recorded_nuget_404()]).is_none());
        let other = serde_json::json!({"name": "X", "status": "error", "error": "timeout"});
        assert!(server_route_hint("nuget", &[other]).is_none());
    }

    #[test]
    fn a_server_failure_carries_the_status_the_failed_count_sums() {
        let entry = server_failure("no tenant");
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["error"], "no tenant");
    }

    fn empty_ws() -> Workspace {
        Workspace::new()
    }

    /// A project listing Sandbox first and Production second used to download
    /// from whichever entry happened to be first, with no way to name one and
    /// no message saying which was picked.
    #[tokio::test]
    async fn download_symbols_rejects_a_malformed_config_name() {
        let ws = empty_ws();
        for params in [
            serde_json::json!({ "source": "server", "config": 7 }),
            serde_json::json!({ "source": "server", "config": "  " }),
        ] {
            let response = dispatch_download_symbols(&ws, 1, &params).await;
            let error = response.error.expect("a malformed config must be rejected");
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
            assert!(error.message.contains("config"), "{}", error.message);
        }
    }

    #[tokio::test]
    async fn a_named_config_that_does_not_exist_is_reported_not_silently_replaced() {
        let configs = [al_bc::launch::BcServerConfig {
            name: "Sandbox".to_string(),
            environment_type: al_bc::launch::EnvironmentType::Sandbox,
            server: None,
            server_instance: None,
            port: None,
            environment_name: Some("Sandbox".to_string()),
            tenant: None,
            authentication: al_bc::launch::AuthMethod::AAD,
            accept_invalid_certs: false,
            debug_args: serde_json::Value::Null,
        }];
        let ws = empty_ws();
        let entries = download_dependency_wave(
            &ws,
            "server",
            &[],
            std::path::Path::new("/nonexistent"),
            &configs,
            Some("Production"),
        )
        .await;
        let error = entries[0]["error"].as_str().expect("an error entry");
        assert!(error.contains("Production"), "{error}");
        assert!(error.contains("Sandbox"), "{error}");
    }

    #[test]
    fn refresh_after_download_returns_zero_for_empty_result() {
        let ws = empty_ws();
        let before = ws.symbols.len();
        let loaded = refresh_workspace_after_download(&ws, &[]).unwrap();
        assert_eq!(loaded, 0);
        assert_eq!(
            ws.symbols.len(),
            before,
            "empty result must not touch the index"
        );
    }

    #[test]
    fn refresh_after_download_skips_failed_downloads() {
        let ws = empty_ws();
        let before = ws.symbols.len();
        let result = vec![
            serde_json::json!({"name":"pkg1","status":"error","error":"network"}),
            serde_json::json!({"name":"pkg2","status":"error","error":"403"}),
        ];
        let loaded = refresh_workspace_after_download(&ws, &result).unwrap();
        assert_eq!(loaded, 0);
        assert_eq!(
            ws.symbols.len(),
            before,
            "failed downloads must not touch the index"
        );
    }

    #[test]
    fn refresh_after_download_attempts_load_for_ok_paths() {
        let ws = empty_ws();
        let tmp = tempfile::TempDir::new().unwrap();
        let bogus = tmp.path().join("nonexistent.app");
        let result = vec![serde_json::json!({
            "name": "pkg",
            "status": "ok",
            "path": bogus.display().to_string()
        })];
        let error = refresh_workspace_after_download(&ws, &result)
            .expect_err("unreadable successful-download path must fail");
        assert!(error.contains(&bogus.display().to_string()), "{error}");
    }

    #[test]
    fn refresh_after_download_rejects_poisoned_inventory_before_symbol_mutation() {
        let ws = std::sync::Arc::new(empty_ws());
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.package_info.write().unwrap();
            panic!("poison package inventory for test");
        })
        .join();
        let before = ws.symbols.len();
        let result = vec![serde_json::json!({
            "name": "pkg",
            "status": "ok",
            "path": "/definitely/not/readable.app"
        })];

        let error = refresh_workspace_after_download(&ws, &result)
            .expect_err("poisoned inventory must reject the refresh");
        assert!(
            error.contains("package inventory lock is poisoned"),
            "{error}"
        );
        assert_eq!(ws.symbols.len(), before);
    }

    #[tokio::test]
    async fn clear_cache_reports_inspection_errors_instead_of_missing_cache() {
        let temp = tempfile::tempdir().unwrap();
        let parent_file = temp.path().join("not-a-directory");
        std::fs::write(&parent_file, b"x").unwrap();
        let response = clear_cache_dir(9, parent_file.join("index")).await;
        assert!(response.result.is_none());
        let error = response.error.expect("inspection failure must be explicit");
        assert_eq!(error.code, error_codes::INTERNAL_ERROR);
        assert!(error.message.contains("Could not inspect cache directory"));
    }

    #[tokio::test]
    async fn clear_cache_deletes_existing_directory_and_reports_missing_as_noop() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("index");
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(cache.join("entry"), b"x").unwrap();
        let removed = clear_cache_dir(10, cache.clone()).await;
        assert!(removed.error.is_none(), "{:?}", removed.error);
        assert_eq!(removed.result.as_ref().unwrap()["existed"], true);
        assert_eq!(removed.result.as_ref().unwrap()["deleted"], true);
        assert!(!cache.exists());

        let missing = clear_cache_dir(11, cache).await;
        assert!(missing.error.is_none(), "{:?}", missing.error);
        assert_eq!(missing.result.as_ref().unwrap()["existed"], false);
        assert_eq!(missing.result.as_ref().unwrap()["deleted"], false);
    }

    #[tokio::test]
    async fn authenticate_status_no_tenants_returns_empty_list() {
        let ws = empty_ws();
        let resp = dispatch_authenticate(&ws, 1, &serde_json::json!({ "cmd": "status" })).await;
        assert!(resp.error.is_none(), "got error: {:?}", resp.error);
        let tenants = resp
            .result
            .as_ref()
            .and_then(|v| v.get("tenants"))
            .and_then(|v| v.as_array())
            .expect("tenants array");
        assert!(tenants.is_empty(), "no project tenants → empty list");
    }

    #[tokio::test]
    async fn authenticate_clear_no_tenants_clears_zero() {
        let ws = empty_ws();
        let resp = dispatch_authenticate(&ws, 2, &serde_json::json!({ "cmd": "clear" })).await;
        assert!(resp.error.is_none(), "got error: {:?}", resp.error);
        assert_eq!(
            resp.result
                .as_ref()
                .and_then(|v| v.get("cleared"))
                .and_then(|v| v.as_u64()),
            Some(0),
            "no tenants → cleared count of 0"
        );
    }

    #[tokio::test]
    async fn download_symbols_rejects_unknown_source_before_project_or_network_access() {
        let ws = empty_ws();
        for source in [
            serde_json::json!("definitely-invalid"),
            serde_json::json!("NuGet"),
            serde_json::Value::Null,
            serde_json::json!(1),
        ] {
            let response =
                dispatch_download_symbols(&ws, 1, &serde_json::json!({"source": source})).await;
            let error = response.error.expect("invalid source must fail");
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
            assert!(error.message.contains("source"), "{}", error.message);
        }
    }

    #[tokio::test]
    async fn clear_cache_reports_shape_and_no_error() {
        // Run against a temp directory: the real index belongs to the editor's al-lsp.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("index")).unwrap();
        let resp = clear_cache_dir(7, tmp.path().join("index")).await;
        assert!(resp.error.is_none(), "transport error: {:?}", resp.error);
        let r = resp.result.expect("result");
        for key in ["deleted", "existed", "path", "error"] {
            assert!(r.get(key).is_some(), "clearCache result missing `{key}`");
        }
        assert!(
            r.get("deleted").and_then(|v| v.as_bool()).is_some(),
            "`deleted` must be a bool"
        );
    }

    /// One launch configuration naming `tenant`, with the launch file's flag.
    fn launch_config(
        environment_type: al_bc::launch::EnvironmentType,
        tenant: &str,
        accept_invalid_certs: bool,
    ) -> al_bc::launch::BcServerConfig {
        al_bc::launch::BcServerConfig {
            name: "Sandbox".to_string(),
            environment_type,
            server: None,
            server_instance: None,
            port: None,
            environment_name: Some("Sandbox".to_string()),
            tenant: Some(tenant.to_string()),
            authentication: al_bc::launch::AuthMethod::AAD,
            accept_invalid_certs,
            debug_args: serde_json::Value::Null,
        }
    }

    /// A workspace whose project has one launch configuration, for `tenant`.
    async fn workspace_with_tenant(root: &std::path::Path, tenant: &str) -> Workspace {
        workspace_with_tenants(root, &[tenant]).await
    }

    async fn workspace_with_tenants(root: &std::path::Path, tenants: &[&str]) -> Workspace {
        let ws = empty_ws();
        let manifest = al_project::project::AppManifest {
            id: "root-id".to_string(),
            name: "Root App".to_string(),
            publisher: "Tests".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: Vec::new(),
            application: None,
            platform: None,
            runtime: None,
        };
        *ws.project.write().await = Some(al_project::project::AlProject {
            root: root.to_path_buf(),
            app_json: manifest,
            packages_dir: root.join(".alpackages"),
            packages: Vec::new(),
            server_configs: tenants
                .iter()
                .map(|tenant| launch_config(al_bc::launch::EnvironmentType::Sandbox, tenant, false))
                .collect(),
            launch_config_error: None,
        });
        ws
    }

    #[test]
    fn effective_insecure_tls_needs_both_flags() {
        use al_bc::launch::EnvironmentType::{OnPrem, Sandbox};
        let allowed = al_project::trust::CredentialAuthorization {
            may_accept_invalid_certs: true,
        };
        let refused = al_project::trust::CredentialAuthorization {
            may_accept_invalid_certs: false,
        };
        // A cloud tenant gets no credential permission, so its launch flag has no effect.
        assert!(!effective_insecure_tls(
            &launch_config(Sandbox, TEST_DEMO_TENANT, true),
            &refused
        ));
        assert!(effective_insecure_tls(
            &launch_config(OnPrem, TEST_DEMO_TENANT, true),
            &allowed
        ));
        assert!(!effective_insecure_tls(
            &launch_config(OnPrem, TEST_DEMO_TENANT, false),
            &allowed
        ));
    }

    #[tokio::test]
    async fn status_with_tenant_lists_only_that_tenant() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace_with_tenant(tmp.path(), TEST_DEMO_TENANT).await;

        // Case and surrounding spaces do not stop the match.
        let typed = format!("  {}  ", TEST_DEMO_TENANT.to_ascii_uppercase());
        let resp = dispatch_authenticate(
            &ws,
            1,
            &serde_json::json!({ "cmd": "status", "tenant": typed }),
        )
        .await;
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let body = resp.result.expect("result");
        let tenants = body["tenants"].as_array().expect("tenants array");
        assert_eq!(tenants.len(), 1, "{tenants:?}");
        assert_eq!(tenants[0]["tenant"], TEST_DEMO_TENANT);
        assert_eq!(tenants[0]["configured"], true);

        // A tenant the project does not configure gets one unconfigured entry.
        let other = "00000000-0000-0000-0000-000000000000";
        let resp = dispatch_authenticate(
            &ws,
            2,
            &serde_json::json!({ "cmd": "status", "tenant": other }),
        )
        .await;
        let body = resp.result.expect("result");
        let tenants = body["tenants"].as_array().expect("tenants array");
        assert_eq!(tenants.len(), 1, "{tenants:?}");
        assert_eq!(tenants[0]["tenant"], other);
        assert_eq!(tenants[0]["authenticated"], false);
        assert_eq!(tenants[0]["configured"], false);
    }

    #[tokio::test]
    async fn clear_matches_tenant_case_insensitively() {
        // A tenant no real account uses, so the keyring has no entry for it.
        const TENANT: &str = "a3a3a3a3-0000-4000-8000-00000000c1ea";
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace_with_tenant(tmp.path(), TENANT).await;
        let file = al_symbols::oauth::token_cache_path(TENANT);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"{}").unwrap();

        let typed = format!(" {} ", TENANT.to_ascii_uppercase());
        let resp = dispatch_authenticate(
            &ws,
            1,
            &serde_json::json!({ "cmd": "clear", "tenant": typed }),
        )
        .await;
        assert!(resp.error.is_none(), "{:?}", resp.error);
        assert_eq!(resp.result.expect("result")["cleared"], 1);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn clear_removes_a_token_for_a_tenant_the_project_does_not_list() {
        const LISTED: &str = "a3a3a3a3-0000-4000-8000-00000000c1eb";
        const UNLISTED: &str = "a3a3a3a3-0000-4000-8000-00000000c1ec";
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace_with_tenant(tmp.path(), LISTED).await;
        let file = al_symbols::oauth::token_cache_path(UNLISTED);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"{}").unwrap();

        let resp = dispatch_authenticate(
            &ws,
            1,
            &serde_json::json!({ "cmd": "clear", "tenant": UNLISTED }),
        )
        .await;
        assert_eq!(resp.result.expect("result")["cleared"], 1);
        assert!(!file.exists());
    }

    /// Two tenants the project lists, each with a cached sign-in file. No
    /// real account uses these tenants. The tests of one run share the cache
    /// folder, so each test passes tenants of its own.
    async fn two_signed_in_tenants(
        root: &std::path::Path,
        tenants: [&str; 2],
    ) -> (Workspace, [std::path::PathBuf; 2]) {
        let ws = workspace_with_tenants(root, &tenants).await;
        let files = tenants.map(al_symbols::oauth::token_cache_path);
        for file in &files {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"{}").unwrap();
        }
        (ws, files)
    }

    /// A mock sign-in prompt with a made up code reaches the response's
    /// messages, and the log notes only that a message was sent.
    #[test]
    fn a_sign_in_prompt_reaches_stderr_only_when_it_is_a_terminal() {
        let message = "Open https://microsoft.com/devicelogin and enter code: USERMARK";
        let mut terminal = Vec::new();
        announce_sign_in_to(&mut terminal, true, message);
        assert!(String::from_utf8(terminal).unwrap().contains("USERMARK"));
        let mut file = Vec::new();
        announce_sign_in_to(&mut file, false, message);
        assert!(file.is_empty(), "written without a terminal");
    }

    #[test]
    fn a_sign_in_prompt_reaches_the_client_and_not_the_log() {
        #[derive(Clone, Default)]
        struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
            type Writer = CapturedLog;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let sink = sign_in_sink(std::sync::Arc::clone(&messages));
            sink("Open https://microsoft.com/devicelogin and enter code: USERMARK");
        });
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

        assert!(messages.lock().unwrap()[0].contains("USERMARK"));
        assert!(text.contains("a sign-in message was"), "{text}");
        assert!(!text.contains("USERMARK"), "{text}");
        assert!(!text.contains("devicelogin"), "{text}");
    }

    #[tokio::test]
    async fn a_malformed_tenant_selector_clears_no_sign_in() {
        let tmp = tempfile::tempdir().unwrap();
        let (ws, files) = two_signed_in_tenants(
            tmp.path(),
            [
                "a3a3a3a3-0000-4000-8000-00000000c1f1",
                "a3a3a3a3-0000-4000-8000-00000000c1f2",
            ],
        )
        .await;
        for tenant in [
            serde_json::json!(""),
            serde_json::json!("   "),
            serde_json::Value::Null,
            serde_json::json!(7),
            serde_json::json!(true),
            serde_json::json!(["a3a3a3a3-0000-4000-8000-00000000c1f1"]),
            serde_json::json!({}),
        ] {
            for cmd in ["clear", "status"] {
                let params = serde_json::json!({ "cmd": cmd, "tenant": tenant });
                let resp = dispatch_authenticate(&ws, 1, &params).await;
                let error = resp
                    .error
                    .unwrap_or_else(|| panic!("{cmd} with tenant {tenant} must be refused"));
                assert_eq!(error.code, error_codes::INVALID_PARAMS, "{cmd} {tenant}");
                assert!(error.message.contains("'tenant'"), "{}", error.message);
            }
            for file in &files {
                assert!(file.exists(), "tenant {tenant} removed {}", file.display());
            }
        }

        // A well formed tenant the project does not list touches only its own entry.
        let params = serde_json::json!({
            "cmd": "clear",
            "tenant": "a3a3a3a3-0000-4000-8000-00000000c1f3"
        });
        let resp = dispatch_authenticate(&ws, 2, &params).await;
        assert_eq!(resp.result.expect("result")["cleared"], 0);
        for file in &files {
            assert!(file.exists(), "{}", file.display());
        }

        // With no tenant at all, clear signs out of every tenant the project lists.
        let resp = dispatch_authenticate(&ws, 3, &serde_json::json!({ "cmd": "clear" })).await;
        assert_eq!(resp.result.expect("result")["cleared"], 2);
        for file in &files {
            assert!(!file.exists(), "{}", file.display());
        }
    }

    #[tokio::test]
    async fn an_unknown_authenticate_command_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (ws, files) = two_signed_in_tenants(
            tmp.path(),
            [
                "a3a3a3a3-0000-4000-8000-00000000c1f4",
                "a3a3a3a3-0000-4000-8000-00000000c1f5",
            ],
        )
        .await;
        for cmd in [
            serde_json::json!("logout"),
            serde_json::json!("CLEAR"),
            serde_json::json!(""),
            serde_json::json!(1),
            serde_json::Value::Null,
        ] {
            let resp = dispatch_authenticate(&ws, 1, &serde_json::json!({ "cmd": cmd })).await;
            let error = resp
                .error
                .unwrap_or_else(|| panic!("cmd {cmd} must be refused"));
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{cmd}");
            assert!(error.message.contains("'cmd'"), "{}", error.message);
        }
        for file in &files {
            assert!(file.exists(), "{}", file.display());
        }
    }

    #[tokio::test]
    async fn login_without_declared_tenant_is_refused() {
        // The launch configuration names the tenant, but the CLI scope declares
        // none, so the guard refuses before any token request.
        al_bc::tenant_guard::install_test_registry();
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace_with_tenant(tmp.path(), TEST_DEMO_TENANT).await;
        let params = serde_json::json!({ "cmd": "login", "tenant": TEST_DEMO_TENANT });
        let resp = scope_declaration(
            Declaration::default(),
            dispatch_authenticate(&ws, 3, &params),
        )
        .await;
        let error = resp
            .error
            .expect("login with no declared tenant must be refused");
        assert_eq!(error.code, error_codes::INVALID_PARAMS);
        assert!(error.message.contains("--tenant"), "{}", error.message);
    }

    #[tokio::test]
    async fn login_without_tenant_is_refused() {
        let ws = empty_ws();
        let resp = dispatch_authenticate(&ws, 4, &serde_json::json!({ "cmd": "login" })).await;
        let error = resp.error.expect("login with no tenant must be refused");
        assert_eq!(error.code, error_codes::INVALID_PARAMS);
        assert!(
            error.message.contains("pass --tenant <GUID>"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn login_without_a_launch_configuration_says_so() {
        let ws = empty_ws();
        let params = serde_json::json!({
            "cmd": "login",
            "tenant": "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d"
        });
        let resp = dispatch_authenticate(&ws, 5, &params).await;
        let error = resp.error.expect("login with no configuration is refused");
        assert_eq!(error.message, al_bc::launch::NO_LAUNCH_CONFIGURATION);
    }
}
