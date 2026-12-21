//! `publish` dispatcher: compile the project and upload it to the BC dev API.
//!
//! This is the only publish entry point the daemon, MCP and `al-explorer
//! publish` share. `al_publish::publish` owns the pipeline; nothing here
//! reimplements a step of it.

use al_protocol::jsonrpc::{error_codes, Response, RpcError};
use al_workspace::Workspace;

use crate::server::daemon::build_dispatch::{ERR_INITIALIZING, ERR_NO_PROJECT};
use crate::server::daemon::read_with_wait;

fn failure(id: u64, message: String) -> Response {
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

/// What a publish request asks for.
#[derive(Debug, PartialEq, Eq)]
struct PublishParams {
    config: Option<String>,
    incremental: bool,
    allow_unverified_native: bool,
}

/// A boolean parameter that is false when absent.
fn flag(params: &serde_json::Value, name: &str) -> Result<bool, String> {
    match params.get(name) {
        None => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("'{name}' must be a boolean when supplied")),
    }
}

/// `config`, `incremental` and `allowUnverifiedNative` from the request. A
/// value of the wrong type is an error: read as absent, a malformed `config`
/// published the first configuration of the project.
fn publish_params(params: &serde_json::Value) -> Result<PublishParams, String> {
    let config = match params.get("config") {
        None => None,
        Some(serde_json::Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
        Some(_) => return Err("'config' must be a non-empty string when supplied".to_string()),
    };
    Ok(PublishParams {
        config,
        incremental: flag(params, "incremental")?,
        allow_unverified_native: flag(params, "allowUnverifiedNative")?,
    })
}

pub(in crate::server::daemon) async fn dispatch_publish(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let request = match publish_params(params) {
        Ok(read) => read,
        Err(message) => return Response::error(id, error_codes::INVALID_PARAMS, message),
    };
    let project = match read_with_wait(&workspace.project).await {
        Ok(guard) => guard.clone(),
        Err(_) => return failure(id, ERR_INITIALIZING.to_string()),
    };
    let Some(project_root) = project.as_ref().map(|project| project.root.clone()) else {
        return failure(id, ERR_NO_PROJECT.to_string());
    };

    let mut config = al_publish::PublishConfig::new(project_root);
    config.config_name = request.config;
    config.incremental = request.incremental;
    config.allow_unverified_native = request.allow_unverified_native;

    match al_publish::publish(workspace, &config).await {
        Ok(result) => match serde_json::to_value(&result) {
            Ok(value) => Response {
                id,
                result: Some(value),
                error: None,
                ..Default::default()
            },
            Err(error) => failure(id, format!("serializing publish result: {error}")),
        },
        Err(error) => failure(id, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `config`, `incremental` or `allowUnverifiedNative` of the wrong type stops the publish before
    /// the project is looked up, so nothing is compiled or uploaded.
    #[tokio::test]
    async fn a_malformed_config_or_incremental_is_refused() {
        let workspace = Workspace::new();
        for (params, field) in [
            (serde_json::json!({"config": 5}), "config"),
            (serde_json::json!({"config": null}), "config"),
            (serde_json::json!({"config": " "}), "config"),
            (serde_json::json!({"incremental": "yes"}), "incremental"),
            (serde_json::json!({"incremental": null}), "incremental"),
            (
                serde_json::json!({"allowUnverifiedNative": "yes"}),
                "allowUnverifiedNative",
            ),
        ] {
            let response = dispatch_publish(&workspace, 1, &params).await;
            let error = response.error.expect("refused");
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{params}");
            assert!(error.message.contains(field), "{params}: {}", error.message);
        }
        assert_eq!(
            publish_params(&serde_json::json!({"config": "Cloud", "incremental": true})),
            Ok(PublishParams {
                config: Some("Cloud".to_string()),
                incremental: true,
                allow_unverified_native: false,
            })
        );
        assert_eq!(
            publish_params(&serde_json::json!({"allowUnverifiedNative": true})),
            Ok(PublishParams {
                config: None,
                incremental: false,
                allow_unverified_native: true,
            })
        );
    }
}
