//! Debug/launch configuration types and parsing.
//!
//! Reads BC server connection details from debug configuration files.
//! Supports both Zed (`.zed/debug.json`) and VS Code (`.vscode/launch.json`).

use std::path::{Path, PathBuf};

use al_types::strip_json_comments;
use serde::Deserialize;
use thiserror::Error;
use tracing::{debug, warn};

use al_types::AppDependency;

pub use al_types::EnvironmentType;

pub use al_types::AuthMethod;

#[derive(Debug, Clone)]
pub struct DebugConfigFile {
    pub path: PathBuf,
    pub configs: Vec<BcServerConfig>,
}

#[derive(Debug, Error)]
#[error("Invalid AL launch configuration at '{}': {message}", path.display())]
pub struct LaunchConfigError {
    pub path: PathBuf,
    pub message: String,
}

impl LaunchConfigError {
    fn new(path: &Path, error: impl std::fmt::Display) -> Self {
        Self {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BcServerConfig {
    pub name: String,
    pub environment_type: EnvironmentType,
    /// On-prem server URL (e.g., `https://erp.example.com`)
    pub server: Option<String>,
    /// On-prem server instance name (e.g., "BC")
    pub server_instance: Option<String>,
    /// Dev services port (default 7049)
    pub port: Option<u16>,
    /// Cloud environment name (e.g., "Sandbox")
    pub environment_name: Option<String>,
    /// Tenant ID (Azure AD domain or "default" for on-prem)
    pub tenant: Option<String>,
    pub authentication: AuthMethod,
    /// Accept invalid/self-signed TLS certificates. Defaults to `false`.
    /// Set to `true` only for on-prem servers with self-signed certs.
    pub accept_invalid_certs: bool,
    /// Complete launch/debug object as written by the user. Connection,
    /// publishing, test, and native-DAP consumers share this parsed source so
    /// debug-only fields are not silently discarded by the connection model.
    pub debug_args: serde_json::Value,
}

impl BcServerConfig {
    /// Construct the `/dev/packages` URL for downloading a single dependency.
    pub fn dev_packages_url(&self, dep: &AppDependency) -> Option<String> {
        let query = format!(
            "publisher={}&appName={}&versionText={}",
            urlencoding::encode(&dep.publisher),
            urlencoding::encode(&dep.name),
            urlencoding::encode(&dep.version),
        );

        match self.environment_type {
            EnvironmentType::OnPrem => {
                let base =
                    onprem_origin(self.server.as_deref()?, self.port, DEFAULT_ONPREM_DEV_PORT)?;
                let instance = instance_segment(self.server_instance.as_deref()?)?;
                let tenant_param = self
                    .tenant
                    .as_deref()
                    .map(|t| format!("&tenant={}", urlencoding::encode(t)))
                    .unwrap_or_default();
                Some(format!(
                    "{}/{}/dev/packages?{}{}",
                    base, instance, query, tenant_param
                ))
            }
            EnvironmentType::Sandbox | EnvironmentType::Production => {
                let tenant = self
                    .tenant
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("default"))?;
                let env_name = self.environment_name.as_deref()?;
                let (tenant, env_name) = cloud_segments(tenant, env_name)
                    .inspect_err(|reason| warn!("refusing a request URL: {reason}"))
                    .ok()?;
                Some(format!(
                    "https://api.businesscentral.dynamics.com/v2.0/{tenant}/{env_name}/dev/packages?{query}"
                ))
            }
        }
    }

    /// `https://api.businesscentral.dynamics.com/v2.0/{tenant}/{environment}`,
    /// the base of every cloud request.
    ///
    /// Standard route checked: Microsoft's `CloudHttpClientFactory` builds this
    /// from the environment name and the token's tenant, and never sends a
    /// literal `default` or `common`. This URL has no token to read the tenant
    /// from, so a missing tenant is an error that names `tenant`
    /// (publish-symbols-02).
    pub fn cloud_base_url(&self) -> Result<String, String> {
        let tenant = self
            .tenant
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("default"))
            .ok_or_else(|| {
                crate::tenant_guard::missing_tenant_message(&format!(
                    "the launch configuration '{}'",
                    self.name
                ))
            })?;
        let (tenant, env_name) = cloud_segments(
            tenant,
            self.environment_name.as_deref().unwrap_or("Sandbox"),
        )?;
        Ok(format!(
            "https://api.businesscentral.dynamics.com/v2.0/{tenant}/{env_name}"
        ))
    }

    pub fn display_name(&self) -> String {
        match self.environment_type {
            EnvironmentType::OnPrem => {
                let server = self
                    .server
                    .as_deref()
                    .map_or_else(|| "?".to_string(), without_user_info);
                let instance = self.server_instance.as_deref().unwrap_or("?");
                format!("{}/{}", server, instance)
            }
            EnvironmentType::Sandbox | EnvironmentType::Production => {
                let env = self.environment_name.as_deref().unwrap_or("?");
                format!("BC Cloud ({})", env)
            }
        }
    }
}

/// Choose the launch configuration a command should act on.
///
/// A named configuration must match exactly: falling back to the first entry
/// would mask a typo and could route a symbol download or a test run at the
/// wrong Business Central environment. With no name, the first entry is the
/// project's own default, and the caller reports which one that was so the
/// choice is never silent.
pub fn pick_config<'a>(
    configs: &'a [BcServerConfig],
    requested_name: Option<&str>,
) -> Result<&'a BcServerConfig, String> {
    match requested_name {
        Some(name) => configs.iter().find(|c| c.name == name).ok_or_else(|| {
            let known: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
            format!("Debug config {name:?} not found. Known configs: {known:?}")
        }),
        None => configs
            .first()
            .ok_or_else(|| "Project debug configuration file has no configs".to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZedDebugConfigJson {
    #[serde(default)]
    label: String,
    #[serde(default)]
    environment_type: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    server_instance: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    environment_name: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    authentication: Option<String>,
    #[serde(default)]
    accept_invalid_certs: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VsCodeLaunchConfigJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    environment_type: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    server_instance: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    environment_name: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    authentication: Option<String>,
    #[serde(default)]
    accept_invalid_certs: bool,
}

/// Why a command that needs a launch configuration stops when
/// [`find_launch_config`] finds none.
pub const NO_LAUNCH_CONFIGURATION: &str = "No debug configuration found in project \
    (.zed/debug.json or .vscode/launch.json). Create one with `al-explorer init-debug`.";

pub fn find_launch_config(
    project_root: &Path,
) -> Result<Option<DebugConfigFile>, LaunchConfigError> {
    let zed_path = project_root.join(".zed").join("debug.json");
    if launch_file_exists(&zed_path)? {
        match parse_zed_debug_file(&zed_path) {
            Ok(df) if !df.configs.is_empty() => {
                debug!(path = %zed_path.display(), configs = df.configs.len(), "Found Zed debug configuration");
                return Ok(Some(df));
            }
            Ok(_) => {
                debug!(path = %zed_path.display(), "Zed debug.json found but no AL configurations");
            }
            Err(e) => {
                return Err(LaunchConfigError::new(&zed_path, e));
            }
        }
    }

    let vscode_path = project_root.join(".vscode").join("launch.json");
    if launch_file_exists(&vscode_path)? {
        match parse_vscode_launch_file(&vscode_path) {
            Ok(df) if !df.configs.is_empty() => {
                debug!(path = %vscode_path.display(), configs = df.configs.len(), "Found VS Code launch configuration");
                return Ok(Some(df));
            }
            Ok(_) => {
                debug!(path = %vscode_path.display(), "VS Code launch.json found but no AL configurations");
            }
            Err(e) => {
                return Err(LaunchConfigError::new(&vscode_path, e));
            }
        }
    }

    Ok(None)
}

/// The two files a project's debug scenarios come from: `.zed/debug.json`
/// and `.vscode/launch.json`, in that order.
#[must_use]
pub fn launch_file_paths(project_root: &Path) -> [PathBuf; 2] {
    [
        project_root.join(".zed").join("debug.json"),
        project_root.join(".vscode").join("launch.json"),
    ]
}

/// Every launch file the project carries, each parsed on its own.
///
/// [`find_launch_config`] picks one file. Zed offers the scenarios of both, so
/// a caller that has to account for every server a scenario can name reads
/// them all here. A file that does not exist is left out, and a file that
/// fails to parse is an `Err` entry beside the others.
#[must_use]
pub fn launch_files(project_root: &Path) -> Vec<Result<DebugConfigFile, LaunchConfigError>> {
    launch_files_with(project_root, is_al_debug_config)
}

/// Doctor compares only active AL choices. Apply this restriction before
/// deserialization so disabled or other-adapter settings cannot fail the file.
/// Discovery and trust still use the full set from [`launch_files`].
#[must_use]
pub fn active_launch_files(project_root: &Path) -> Vec<Result<DebugConfigFile, LaunchConfigError>> {
    launch_files_with(project_root, |value, key| {
        value.get(key).is_none_or(|kind| kind == "al")
            && value["disabled"] != true
            && value["enabled"] != false
            && is_al_debug_config(value, key)
    })
}

type EntryFilter = fn(&serde_json::Value, &str) -> bool;

fn launch_files_with(
    project_root: &Path,
    include: EntryFilter,
) -> Vec<Result<DebugConfigFile, LaunchConfigError>> {
    let [zed, vscode] = launch_file_paths(project_root);
    let parsers: [(PathBuf, ParseLaunchFile); 2] = [
        (zed, parse_zed_debug_file_with),
        (vscode, parse_vscode_launch_file_with),
    ];
    parsers
        .into_iter()
        .filter_map(|(path, parse)| match launch_file_exists(&path) {
            Ok(false) => None,
            Ok(true) => {
                Some(parse(&path, include).map_err(|error| LaunchConfigError::new(&path, error)))
            }
            Err(error) => Some(Err(error)),
        })
        .collect()
}

type ParseLaunchFile =
    fn(&Path, EntryFilter) -> Result<DebugConfigFile, Box<dyn std::error::Error>>;

fn launch_file_exists(path: &Path) -> Result<bool, LaunchConfigError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(LaunchConfigError::new(path, "path is not a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(LaunchConfigError::new(path, error)),
    }
}

/// Maximum bytes accepted for a debug-config file (Zed `debug.json` or
/// VS Code `launch.json`). Real launch configs are kilobytes at most; 1 MiB
/// is two orders of magnitude past anything legitimate while refusing
/// pathological inputs such as sparse or untrusted files that would OOM
/// the daemon on `read_to_string`.
const MAX_LAUNCH_FILE_BYTES: u64 = 1_048_576;

/// Allowlist check on the `server` field of an OnPrem BC config.
///
/// AL launch configs let users specify the BC server URL freely. A misconfigured
/// or untrusted config could use `file:///etc/passwd` or `gopher://...` and
/// that URL would be handed unchanged to the BC HTTP client. Restrict to
/// http(s):// (the only two schemes the BC dev API uses) or bare hostnames
/// (e.g. `localhost`, which [`server_with_scheme`] reads as https).
///
/// A `server` whose authority holds `@` is refused: `https://bc.corp.local@other.example`
/// sends every request to `other.example`, and [`USER_INFO_REFUSAL`] says so.
pub fn is_safe_http_server(server: &str) -> bool {
    let s = server.trim();
    if s.is_empty() || has_user_info(s) {
        return false;
    }
    if let Some((scheme, _)) = s.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        return scheme == "http" || scheme == "https";
    }
    // A bare host has no `://`, so the only `:` it can carry is a port
    // separator. Reject anything else after it, which catches a scheme written
    // without slashes (`javascript:alert(1)`, `file:/etc/passwd`).
    match s.split_once(':') {
        Some((host, port)) => {
            !host.is_empty() && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
        }
        None => true,
    }
}

/// A setting value as one percent encoded URL path segment. An empty value,
/// `.` and `..` are refused with a text that names `setting`: `url::Url`
/// reads a `.` or `..` segment, encoded or not, as a step in the path, so
/// encoding cannot keep it in place.
pub fn setting_segment(setting: &str, value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value == "." || value == ".." {
        return Err(format!("{setting} must be a name, not empty, `.` or `..`"));
    }
    Ok(urlencoding::encode(value).into_owned())
}

/// `serverInstance` through [`setting_segment`], or `None` with a warning.
#[must_use]
pub fn instance_segment(instance: &str) -> Option<String> {
    setting_segment("serverInstance", instance)
        .inspect_err(|reason| warn!("refusing a request URL: {reason}"))
        .ok()
}

/// The cloud `tenant` and `environmentName` segments of a request URL, in that
/// order, or the refusal of the first one that fails [`setting_segment`].
pub fn cloud_segments(tenant: &str, environment: &str) -> Result<(String, String), String> {
    Ok((
        setting_segment("tenant", tenant)?,
        setting_segment("environmentName", environment)?,
    ))
}

/// Why an on-premises `server` holding user information is refused.
pub const USER_INFO_REFUSAL: &str = "the `server` value holds user information (text before an \
     `@` in the host part), so requests would go to the host after the `@`. Write the server as \
     `https://host` with no `@`";

/// True when the authority of `server` (the text after `://`, or the whole
/// value for a bare host, up to the first `/`, `\\`, `?` or `#`) holds `@`.
fn has_user_info(server: &str) -> bool {
    let rest = server.split_once("://").map_or(server, |(_, rest)| rest);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
    authority.contains('@')
}

/// `server` with any user information in its authority replaced by `***`,
/// for log lines and messages. A value with user information can hold a
/// password.
#[must_use]
pub fn without_user_info(server: &str) -> String {
    let (scheme, rest) = match server.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), server),
    };
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rfind('@') {
        Some(at) => format!("{scheme}***{}{tail}", &authority[at..]),
        None => server.to_string(),
    }
}

/// `url` for a log line or an error message: the scheme, host and port, with
/// user information as `***`. The path, query and fragment are dropped, as a
/// feed can carry its key in the path, a dev-packages or sign-in URL carries
/// the tenant and environment there, and a query can carry a signature.
#[must_use]
pub fn url_for_log(url: &str) -> String {
    let url = url.trim();
    if let Ok(parsed) = url::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let user = if parsed.username().is_empty() && parsed.password().is_none() {
                ""
            } else {
                "***@"
            };
            let port = parsed
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            return format!("{}://{user}{host}{port}", parsed.scheme());
        }
    }
    // Not a URL with a host: keep the text up to the first `/` or `\` after
    // the scheme. An `@` after that point can follow a password with a `/` in
    // it, where the host cannot be told apart, so nothing past the scheme is
    // kept.
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), url),
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let authority = rest.split(['/', '\\']).next().unwrap_or_default();
    if rest[authority.len()..].contains('@') {
        return format!("{scheme}***");
    }
    match authority.rfind('@') {
        Some(at) => format!("{scheme}***@{}", &authority[at + 1..]),
        None => format!("{scheme}{authority}"),
    }
}

/// `error` with its URL reduced as [`url_for_log`] reduces it, so neither the
/// error's text nor a log line of it carries user information, a path or a
/// query.
#[must_use]
pub fn reqwest_error_for_log(error: reqwest::Error) -> reqwest::Error {
    let Some(mut url) = error.url().cloned() else {
        return error;
    };
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_password(None);
        let _ = url.set_username("***");
    }
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    error.with_url(url)
}

/// The reason `server` is refused, or `None` when [`is_safe_http_server`] accepts it.
#[must_use]
pub fn server_refusal(server: &str) -> Option<&'static str> {
    if is_safe_http_server(server) {
        None
    } else if has_user_info(server.trim()) {
        Some(USER_INFO_REFUSAL)
    } else {
        Some("the `server` value must be http(s):// or a bare host")
    }
}

/// `server` with a scheme, or `None` when it is not an acceptable BC server.
///
/// A bare host is `https`. Every request builder and the credential
/// authorisation in `al_project::trust` read the server through this one
/// function, so the scheme the authorisation judges is the scheme the request
/// uses. It used to prepend `http://`, while the authorisation read the same
/// bare host as `https`, so a trusted `"server": "bc.corp.example"` passed the
/// cleartext rule and then sent Basic credentials over plain HTTP. A server that
/// really is cleartext is written with `http://`, and one that is not loopback
/// also needs `AL_ALLOW_INSECURE_BC_HTTP=1`.
pub fn server_with_scheme(server: &str) -> Option<String> {
    let server = server.trim();
    if let Some(reason) = server_refusal(server) {
        warn!("refusing to build a request URL: {reason}");
        return None;
    }
    // `is_safe_http_server` has already required the scheme, in any case, to
    // be http or https.
    if server.contains("://") {
        return Some(server.to_string());
    }
    Some(format!("https://{server}"))
}

/// BC's documented on-premises dev services port. Used when neither the
/// `port` field nor the `server` string names a port.
pub const DEFAULT_ONPREM_DEV_PORT: u16 = 7049;

/// Scheme, host and port of an on-premises BC server, with no path.
pub fn onprem_origin(server: &str, port: Option<u16>, default_port: u16) -> Option<String> {
    let with_scheme = server_with_scheme(server)?;
    let mut url = url::Url::parse(&with_scheme).ok()?;
    let port = port.or(url.port()).unwrap_or(default_port);
    url.set_port(Some(port)).ok()?;
    Some(format!("{}://{}:{}", url.scheme(), url.host()?, port))
}

fn read_launch_file_capped(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let size = std::fs::metadata(path)?.len();
    if size > MAX_LAUNCH_FILE_BYTES {
        return Err(format!(
            "{} is {} bytes — refusing to parse (cap = {} bytes)",
            path.display(),
            size,
            MAX_LAUNCH_FILE_BYTES
        )
        .into());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Whether a raw debug configuration is an AL one. `kind_key` is `type` in a
/// VS Code `launch.json` and `adapter` in a Zed `debug.json`.
///
/// This has to run before typed deserialization. One unrelated configuration
/// with a same-named key of a different type used to fail `from_value` for the
/// whole file, so no AL configuration was found at all: the VS Code Java
/// "Attach to Remote Program" snippet writes `"port": "<debug port of
/// debuggee>"` verbatim, and `port` is an `Option<u16>` here.
fn is_al_debug_config(value: &serde_json::Value, kind_key: &str) -> bool {
    (value.get(kind_key).and_then(serde_json::Value::as_str) == Some("al")
        || value
            .get("environmentType")
            .and_then(serde_json::Value::as_str)
            .is_some())
        && !is_snapshot_replay_only(value)
}

/// A configuration that only replays a snapshot zip (`snapshotFileName`, no
/// `environmentType`) names no server, so it is not a server configuration.
/// Parsing it as one failed the whole file on the missing `environmentType`.
fn is_snapshot_replay_only(value: &serde_json::Value) -> bool {
    value
        .get("snapshotFileName")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|name| !name.is_empty())
        && value.get("environmentType").is_none()
}

fn parse_zed_debug_file(path: &Path) -> Result<DebugConfigFile, Box<dyn std::error::Error>> {
    parse_zed_debug_file_with(path, is_al_debug_config)
}

fn parse_zed_debug_file_with(
    path: &Path,
    include: EntryFilter,
) -> Result<DebugConfigFile, Box<dyn std::error::Error>> {
    let content = read_launch_file_capped(path)?;
    let clean = strip_json_comments(&content);
    let configs_raw: Vec<serde_json::Value> = serde_json::from_str(&clean)?;

    let configs: Vec<BcServerConfig> = configs_raw
        .into_iter()
        .enumerate()
        .filter(|(_, debug_args)| include(debug_args, "adapter"))
        .map(|(index, debug_args)| {
            let config: ZedDebugConfigJson = serde_json::from_value(debug_args.clone())
                .map_err(|error| format!("configuration {index}: {error}"))?;
            convert_zed_config(config, debug_args)
                .map_err(|error| format!("configuration {index}: {error}"))
        })
        .collect::<Result<Vec<_>, String>>()?;

    Ok(DebugConfigFile {
        path: path.to_path_buf(),
        configs,
    })
}

fn parse_vscode_launch_file(path: &Path) -> Result<DebugConfigFile, Box<dyn std::error::Error>> {
    parse_vscode_launch_file_with(path, is_al_debug_config)
}

fn parse_vscode_launch_file_with(
    path: &Path,
    include: EntryFilter,
) -> Result<DebugConfigFile, Box<dyn std::error::Error>> {
    let content = read_launch_file_capped(path)?;
    let clean = strip_json_comments(&content);
    let raw_value: serde_json::Value = serde_json::from_str(&clean)?;
    let raw_configs = raw_value
        .get("configurations")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let configs: Vec<BcServerConfig> = raw_configs
        .into_iter()
        .enumerate()
        .filter(|(_, debug_args)| include(debug_args, "type"))
        .map(|(index, debug_args)| {
            let config: VsCodeLaunchConfigJson = serde_json::from_value(debug_args.clone())
                .map_err(|error| format!("configuration {index}: {error}"))?;
            convert_vscode_config(config, debug_args)
                .map_err(|error| format!("configuration {index}: {error}"))
        })
        .collect::<Result<Vec<_>, String>>()?;

    Ok(DebugConfigFile {
        path: path.to_path_buf(),
        configs,
    })
}

fn convert_zed_config(
    raw: ZedDebugConfigJson,
    debug_args: serde_json::Value,
) -> Result<BcServerConfig, String> {
    let environment_type = raw
        .environment_type
        .as_deref()
        .ok_or_else(|| "AL configuration is missing environmentType".to_string())?;
    let env_type = parse_environment_type(environment_type)?;
    let auth = parse_auth_method(raw.authentication.as_deref(), &env_type)?;
    Ok(BcServerConfig {
        name: raw.label,
        environment_type: env_type,
        server: raw.server,
        server_instance: raw.server_instance,
        port: raw.port,
        environment_name: raw.environment_name,
        tenant: raw.tenant,
        authentication: auth,
        accept_invalid_certs: raw.accept_invalid_certs,
        debug_args,
    })
}

fn convert_vscode_config(
    raw: VsCodeLaunchConfigJson,
    debug_args: serde_json::Value,
) -> Result<BcServerConfig, String> {
    let environment_type = raw
        .environment_type
        .as_deref()
        .ok_or_else(|| "AL configuration is missing environmentType".to_string())?;
    let env_type = parse_environment_type(environment_type)?;
    let auth = parse_auth_method(raw.authentication.as_deref(), &env_type)?;
    Ok(BcServerConfig {
        name: raw.name,
        environment_type: env_type,
        server: raw.server,
        server_instance: raw.server_instance,
        port: raw.port,
        environment_name: raw.environment_name,
        tenant: raw.tenant,
        authentication: auth,
        accept_invalid_certs: raw.accept_invalid_certs,
        debug_args,
    })
}

/// Read without regard to case, as the debug adapter reads it
/// (`BcDebugConfig::base_url`, `al_project::trust::BcTarget::from_debug`). A
/// spelling the adapter accepted and this parser refused made the whole file
/// unreadable here, so the trust record listed none of its servers.
fn parse_environment_type(s: &str) -> Result<EnvironmentType, String> {
    match s.to_ascii_lowercase().as_str() {
        "onprem" => Ok(EnvironmentType::OnPrem),
        "sandbox" => Ok(EnvironmentType::Sandbox),
        "production" => Ok(EnvironmentType::Production),
        _ => Err(format!(
            "unknown environmentType {s:?}; expected OnPrem, Sandbox, or Production"
        )),
    }
}

fn parse_auth_method(s: Option<&str>, env_type: &EnvironmentType) -> Result<AuthMethod, String> {
    let Some(other) = s else {
        return Ok(if *env_type == EnvironmentType::OnPrem {
            AuthMethod::Windows
        } else {
            AuthMethod::AAD
        });
    };
    match other.to_ascii_lowercase().as_str() {
        "userpassword" => Ok(AuthMethod::UserPassword),
        "windows" => Ok(AuthMethod::Windows),
        "aad" | "microsoftentraid" => Ok(AuthMethod::AAD),
        _ => Err(format!(
            "unknown authentication {other:?}; expected UserPassword, Windows, AAD, or MicrosoftEntraID"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tempdir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "al-bc-launch-test-{}-{}-{}",
            name,
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cloud_base_url_needs_the_tenant_and_never_defaults_it() {
        for tenant in [None, Some(""), Some("default")] {
            let mut config = named_config("Sbx");
            config.tenant = tenant.map(str::to_string);
            let error = config.cloud_base_url().unwrap_err();
            assert!(error.contains("`tenant`"), "{error}");
        }
        let mut config = named_config("Sbx");
        config.tenant = Some("1b7a9471-d313-4aa4-99e8-7a6c762c8e7d".to_string());
        assert_eq!(
            config.cloud_base_url().unwrap(),
            "https://api.businesscentral.dynamics.com/v2.0/1b7a9471-d313-4aa4-99e8-7a6c762c8e7d/Sbx"
        );
    }

    #[test]
    fn cloud_urls_refuse_a_dot_segment_and_name_the_setting() {
        const TENANT: &str = "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d";
        for bad in [".", "..", " .. "] {
            let mut config = named_config("Sbx");
            config.tenant = Some(TENANT.to_string());
            config.environment_name = Some(bad.to_string());
            let error = config.cloud_base_url().unwrap_err();
            assert!(error.contains("environmentName"), "{error}");
            assert!(config.dev_packages_url(&make_dep()).is_none());

            let mut config = named_config("Sbx");
            config.tenant = Some(bad.to_string());
            let error = config.cloud_base_url().unwrap_err();
            assert!(error.contains("tenant"), "{error}");
            assert!(config.dev_packages_url(&make_dep()).is_none());
        }
        assert_eq!(
            setting_segment("environmentName", "").unwrap_err(),
            "environmentName must be a name, not empty, `.` or `..`"
        );
        assert_eq!(setting_segment("tenant", "a.b").unwrap(), "a.b");
    }

    fn named_config(name: &str) -> BcServerConfig {
        BcServerConfig {
            name: name.to_string(),
            environment_type: EnvironmentType::Sandbox,
            server: None,
            server_instance: None,
            port: None,
            environment_name: Some(name.to_string()),
            tenant: None,
            authentication: AuthMethod::AAD,
            accept_invalid_certs: false,
            debug_args: serde_json::Value::Null,
        }
    }

    #[test]
    fn pick_config_without_a_name_takes_the_projects_first_entry() {
        let configs = [named_config("Sandbox"), named_config("Production")];
        assert_eq!(pick_config(&configs, None).unwrap().name, "Sandbox");
    }

    #[test]
    fn pick_config_matches_a_name_exactly_and_never_falls_back() {
        let configs = [named_config("Sandbox"), named_config("Production")];
        assert_eq!(
            pick_config(&configs, Some("Production")).unwrap().name,
            "Production"
        );
        let error = pick_config(&configs, Some("Prodction")).unwrap_err();
        assert!(error.contains("Prodction"), "{error}");
        assert!(
            error.contains("Sandbox") && error.contains("Production"),
            "the error must list the known configs: {error}"
        );
    }

    #[test]
    fn pick_config_on_an_empty_list_is_an_error() {
        assert!(pick_config(&[], None).is_err());
    }

    #[test]
    fn vscode_launch_under_cap_parses() {
        let dir = make_tempdir("under-cap");
        let path = dir.join("launch.json");
        let body = r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "type": "al",
                    "name": "OnPrem",
                    "environmentType": "OnPrem",
                    "server": "http://localhost",
                    "serverInstance": "BC"
                }
            ]
        }"#;
        std::fs::write(&path, body).unwrap();
        let result = parse_vscode_launch_file(&path).expect("under-cap must parse");
        assert_eq!(result.configs.len(), 1);
    }

    #[test]
    fn launch_parsers_preserve_complete_debug_objects() {
        let dir = make_tempdir("preserve-debug-objects");
        let zed_path = dir.join("debug.json");
        let zed_debug = serde_json::json!({
            "adapter": "al",
            "label": "Zed Native",
            "environmentType": "Sandbox",
            "environmentName": "Dev",
            "tenant": "tenant.example",
            "authentication": "AAD",
            "breakOnError": "ExcludeTry",
            "breakOnRecordWrite": "ExcludeTemporary",
            "startupObjectType": "Report",
            "startupObjectId": 50100,
            "startupCompany": "CRONUS UK",
            "enableSqlInformationDebugger": false,
            "longRunningSqlStatementsThreshold": 900
        });
        std::fs::write(
            &zed_path,
            serde_json::to_vec(&serde_json::json!([zed_debug.clone()])).unwrap(),
        )
        .unwrap();
        let zed = parse_zed_debug_file(&zed_path).expect("Zed debug config must parse");
        assert_eq!(zed.configs.len(), 1);
        assert_eq!(zed.configs[0].debug_args, zed_debug);

        let vscode_path = dir.join("launch.json");
        let vscode_debug = serde_json::json!({
            "type": "al",
            "request": "launch",
            "name": "VS Code Native",
            "environmentType": "OnPrem",
            "server": "https://bc.example.test",
            "serverInstance": "BC",
            "authentication": "AAD",
            "breakOnNext": "Background",
            "sessionId": 42,
            "startupObjectType": "Query",
            "startupObjectId": 50101,
            "numberOfSqlStatements": 25,
            "validateServerCertificate": false
        });
        std::fs::write(
            &vscode_path,
            serde_json::to_vec(&serde_json::json!({
                "version": "0.2.0",
                "configurations": [vscode_debug.clone()]
            }))
            .unwrap(),
        )
        .unwrap();
        let vscode =
            parse_vscode_launch_file(&vscode_path).expect("VS Code launch config must parse");
        assert_eq!(vscode.configs.len(), 1);
        assert_eq!(vscode.configs[0].debug_args, vscode_debug);
    }

    #[test]
    fn snapshot_replay_entries_are_not_server_configs() {
        let dir = make_tempdir("snapshot-replay");
        let replay = serde_json::json!({
            "adapter": "al",
            "label": "Replay",
            "request": "launch",
            "snapshotFileName": ".snapshots/x.zip"
        });
        let server = serde_json::json!({
            "adapter": "al",
            "label": "Sandbox",
            "request": "attach",
            "environmentType": "Sandbox",
            "environmentName": "Sandbox",
            "tenant": "tenant.example"
        });

        let replay_only = dir.join("replay-only.json");
        std::fs::write(
            &replay_only,
            serde_json::to_vec(&serde_json::json!([replay.clone()])).unwrap(),
        )
        .unwrap();
        let parsed = parse_zed_debug_file(&replay_only).expect("replay-only file must parse");
        assert!(parsed.configs.is_empty());

        let mixed = dir.join("mixed.json");
        std::fs::write(
            &mixed,
            serde_json::to_vec(&serde_json::json!([replay, server])).unwrap(),
        )
        .unwrap();
        let parsed = parse_zed_debug_file(&mixed).expect("mixed file must parse");
        assert_eq!(parsed.configs.len(), 1);
        assert_eq!(parsed.configs[0].name, "Sandbox");

        let vscode = dir.join("launch.json");
        std::fs::write(
            &vscode,
            serde_json::to_vec(&serde_json::json!({
                "version": "0.2.0",
                "configurations": [{
                    "type": "al",
                    "name": "Replay",
                    "request": "launch",
                    "snapshotFileName": ".snapshots/x.zip"
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let parsed = parse_vscode_launch_file(&vscode).expect("replay-only launch.json must parse");
        assert!(parsed.configs.is_empty());
    }

    #[test]
    fn vscode_launch_oversize_is_rejected() {
        let dir = make_tempdir("over-cap");
        let path = dir.join("launch.json");
        // 2 MiB of valid JSON wrapping — well past the 1 MiB cap.
        let body = format!(
            r#"{{"version":"0.2.0","_pad":"{}","configurations":[]}}"#,
            "x".repeat(2 * 1024 * 1024)
        );
        std::fs::write(&path, body).unwrap();
        let err = parse_vscode_launch_file(&path).unwrap_err().to_string();
        assert!(
            err.contains("refusing to parse"),
            "error must mention size refusal: {err}"
        );
    }

    #[test]
    fn zed_debug_oversize_is_rejected() {
        let dir = make_tempdir("zed-over-cap");
        let path = dir.join("debug.json");
        let body = format!(
            r#"[{{"_pad":"{}","adapter":"al","environmentType":"OnPrem","label":"x","server":"http://x","serverInstance":"BC"}}]"#,
            "x".repeat(2 * 1024 * 1024)
        );
        std::fs::write(&path, body).unwrap();
        let err = parse_zed_debug_file(&path).unwrap_err().to_string();
        assert!(
            err.contains("refusing to parse"),
            "error must mention size refusal: {err}"
        );
    }

    #[test]
    fn malformed_zed_config_blocks_vscode_fallback() {
        let dir = make_tempdir("malformed-zed");
        std::fs::create_dir_all(dir.join(".zed")).unwrap();
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(dir.join(".zed/debug.json"), "{not json").unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[{"type":"al","environmentType":"Sandbox"}]}"#,
        )
        .unwrap();

        let error = find_launch_config(&dir).expect_err("invalid preferred config must fail");
        assert!(error.path.ends_with(".zed/debug.json"));
    }

    #[test]
    fn valid_non_al_zed_config_can_fall_back_to_vscode() {
        let dir = make_tempdir("non-al-zed");
        std::fs::create_dir_all(dir.join(".zed")).unwrap();
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".zed/debug.json"),
            r#"[{"adapter":"debugpy","label":"Python"}]"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[{"name":"AL","type":"al","environmentType":"Sandbox"}]}"#,
        )
        .unwrap();

        let file = find_launch_config(&dir)
            .expect("both files are valid")
            .expect("VS Code AL config");
        assert_eq!(file.configs[0].name, "AL");
        assert!(file.path.ends_with(".vscode/launch.json"));
    }

    #[test]
    fn invalid_al_literals_are_configuration_errors() {
        let dir = make_tempdir("invalid-literals");
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        let path = dir.join(".vscode/launch.json");
        std::fs::write(
            &path,
            r#"{"configurations":[{"type":"al","environmentType":"Sandbx"}]}"#,
        )
        .unwrap();
        let error = find_launch_config(&dir).expect_err("unknown environment must fail");
        assert!(error.message.contains("unknown environmentType"));

        std::fs::write(
            &path,
            r#"{"configurations":[{"type":"al","environmentType":"OnPrem","authentication":"NavUserPassword"}]}"#,
        )
        .unwrap();
        let error = find_launch_config(&dir).expect_err("unknown auth must fail");
        assert!(error.message.contains("unknown authentication"));
    }

    /// The debug adapter reads `environmentType` without regard to case, so
    /// this parser does too. A file it rejected was read by the adapter
    /// anyway, and the trust record then listed none of its servers.
    #[test]
    fn environment_type_and_authentication_are_read_in_any_case() {
        let dir = make_tempdir("any-case");
        std::fs::create_dir_all(dir.join(".zed")).unwrap();
        std::fs::write(
            dir.join(".zed/debug.json"),
            r#"[{"adapter":"al","label":"A","environmentType":"onprem",
                 "server":"https://bc.example","authentication":"userpassword"},
                {"adapter":"al","label":"B","environmentType":"SANDBOX",
                 "authentication":"microsoftentraid"}]"#,
        )
        .unwrap();

        let file = find_launch_config(&dir).unwrap().unwrap();
        assert_eq!(file.configs[0].environment_type, EnvironmentType::OnPrem);
        assert_eq!(file.configs[0].authentication, AuthMethod::UserPassword);
        assert_eq!(file.configs[1].environment_type, EnvironmentType::Sandbox);
        assert_eq!(file.configs[1].authentication, AuthMethod::AAD);
    }

    #[test]
    fn launch_files_reads_each_file_on_its_own() {
        let dir = make_tempdir("both-files");
        assert!(launch_files(&dir).is_empty());

        std::fs::create_dir_all(dir.join(".zed")).unwrap();
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".zed/debug.json"),
            r#"[{"adapter":"al","label":"Cloud","environmentType":"Sandbox"}]"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[{"name":"Lab","type":"al","environmentType":"OnPrem",
                "server":"https://lab.example"},{"type":"al","environmentType":"Bogus"}]}"#,
        )
        .unwrap();

        let files = launch_files(&dir);
        assert_eq!(files.len(), 2);
        let zed = files[0].as_ref().unwrap();
        assert!(zed.path.ends_with(".zed/debug.json"));
        assert_eq!(zed.configs[0].name, "Cloud");
        let vscode = files[1].as_ref().unwrap_err();
        assert!(vscode.path.ends_with(".vscode/launch.json"));
        assert!(vscode.message.contains("Bogus"), "{}", vscode.message);
    }

    #[test]
    fn active_filter_does_not_change_launch_discovery() {
        let dir = make_tempdir("active-filter");
        std::fs::create_dir_all(dir.join(".zed")).unwrap();
        std::fs::write(
            dir.join(".zed/debug.json"),
            r#"[{"adapter":"al","disabled":true},{"environmentType":"Sandbox"}]"#,
        )
        .unwrap();

        assert!(find_launch_config(&dir).is_err());
        assert!(launch_files(&dir)[0].is_err());
        let active = active_launch_files(&dir);
        let configs = &active[0].as_ref().unwrap().configs;
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].environment_type, EnvironmentType::Sandbox);
    }

    #[test]
    fn missing_launch_files_are_distinct_from_invalid_files() {
        let dir = make_tempdir("missing");
        assert!(find_launch_config(&dir)
            .expect("missing files are valid absence")
            .is_none());

        std::fs::create_dir_all(dir.join(".zed/debug.json")).unwrap();
        let error = find_launch_config(&dir).expect_err("directory is not a config file");
        assert!(error.message.contains("not a regular file"));
    }

    #[test]
    fn server_scheme_allowlist_accepts_http_and_bare_host() {
        assert!(is_safe_http_server("http://localhost"));
        assert!(is_safe_http_server("https://bc.example.com"));
        assert!(is_safe_http_server("HTTP://CASE-INSENSITIVE"));
        assert!(is_safe_http_server("localhost"));
        assert!(is_safe_http_server("localhost:7048"));
        assert!(is_safe_http_server("bc.example.com"));
    }

    #[test]
    fn server_scheme_allowlist_rejects_unsafe_schemes() {
        assert!(!is_safe_http_server("file:///etc/passwd"));
        assert!(!is_safe_http_server("gopher://example.com"));
        assert!(!is_safe_http_server("javascript://alert(1)"));
        assert!(!is_safe_http_server("ftp://example.com"));
        assert!(!is_safe_http_server(""));
        assert!(!is_safe_http_server("   "));
    }

    #[test]
    fn server_instance_is_one_path_segment() {
        let base = "https://bc.corp.local:7049";
        for instance in ["a/b", "a?b", "a#b", "../admin", "BC 240"] {
            let segment = instance_segment(instance).expect(instance);
            let url = url::Url::parse(&format!("{base}/{segment}/dev/packages")).unwrap();
            assert_eq!(url.host_str(), Some("bc.corp.local"), "{instance}");
            assert_eq!(url.query(), None, "{instance}");
            assert_eq!(url.fragment(), None, "{instance}");
            let segments: Vec<&str> = url.path_segments().unwrap().collect();
            assert_eq!(segments.len(), 3, "{instance}: {url}");
            assert_eq!(segments[1..], ["dev", "packages"], "{instance}: {url}");
        }
        for instance in ["", " ", ".", ".."] {
            assert_eq!(instance_segment(instance), None, "{instance:?}");
        }
        let mut cfg = onprem_config();
        cfg.server_instance = Some("..".to_string());
        assert!(cfg.dev_packages_url(&make_dep()).is_none());
    }

    #[test]
    fn a_url_for_a_log_keeps_its_scheme_host_and_port_only() {
        let mut url = url::Url::parse("https://feed.example/PATHMARK/v3/index.json").unwrap();
        url.set_username("someone").unwrap();
        url.set_password(Some("PASSMARK")).unwrap();
        url.set_query(Some("sig=QUERYMARK"));
        url.set_fragment(Some("FRAGMARK"));
        assert_eq!(url_for_log(url.as_str()), "https://***@feed.example");
        assert_eq!(url_for_log("feed.example/a#b"), "feed.example");
        assert_eq!(
            url_for_log("https://feed.example:8443/a"),
            "https://feed.example:8443"
        );
        assert_eq!(url_for_log("https://feed.example"), "https://feed.example");
        assert_eq!(url_for_log("http://h?KEY#F"), "http://h");
        assert_eq!(url_for_log(r"http://h\PATHMARK"), "http://h");
        assert_eq!(url_for_log("feed.example/a@PATHMARK/b"), "***");
        assert_eq!(
            url_for_log("https://feed.example:x/a@PATHMARK"),
            "https://***"
        );
        assert_eq!(
            url_for_log("https://user:PA/SS@feed.example/p"),
            "https://***"
        );
        assert_eq!(
            url_for_log("user:PASSMARK@feed.example:x/p"),
            "***@feed.example:x"
        );
    }

    #[test]
    fn a_refused_server_keeps_the_entire_setting_out_of_the_warning() {
        use std::io::{Read, Seek};

        let mut log = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.try_clone().unwrap())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            assert!(server_with_scheme("https://USERMARK@host/PATHMARK?sig=QUERYMARK").is_none());
        });
        log.rewind().unwrap();
        let mut text = String::new();
        log.read_to_string(&mut text).unwrap();
        assert!(text.contains("refusing to build a request URL"), "{text}");
        for marker in ["USERMARK", "PATHMARK", "QUERYMARK"] {
            assert!(!text.contains(marker), "{marker} in the warning: {text}");
        }
    }

    #[test]
    fn user_information_is_kept_out_of_log_text() {
        assert_eq!(
            without_user_info("http://admin@bc.corp.local:7049/BC"),
            "http://***@bc.corp.local:7049/BC"
        );
        assert_eq!(without_user_info("bc.corp.local"), "bc.corp.local");
        let config = BcServerConfig {
            name: "on-prem".into(),
            environment_type: EnvironmentType::OnPrem,
            server: Some("http://admin@bc.corp.local".into()),
            server_instance: Some("BC".into()),
            port: None,
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::Windows,
            accept_invalid_certs: false,
            debug_args: serde_json::Value::Null,
        };
        assert_eq!(config.display_name(), "http://***@bc.corp.local/BC");
    }

    #[test]
    fn server_with_user_information_is_refused() {
        for server in [
            "https://bc.corp.local@other.example",
            "http://admin@bc.corp.local",
            "bc.corp.local@other.example",
            "bc.corp.local@other.example:7049",
        ] {
            assert!(!is_safe_http_server(server), "{server}");
            assert_eq!(server_refusal(server), Some(USER_INFO_REFUSAL), "{server}");
            assert_eq!(server_with_scheme(server), None, "{server}");
            assert_eq!(onprem_origin(server, None, 7049), None, "{server}");
        }
        // An `@` after the host part is not user information.
        assert!(is_safe_http_server("https://bc.corp.local/BC?x=a@b"));
        assert_eq!(server_refusal("https://bc.corp.local"), None);
    }

    fn make_dep() -> AppDependency {
        AppDependency {
            id: "00000000-0000-0000-0000-000000000000".to_string(),
            name: "My App".to_string(),
            publisher: "Acme".to_string(),
            version: "1.0.0.0".to_string(),
        }
    }

    fn onprem_config() -> BcServerConfig {
        BcServerConfig {
            name: "OnPrem".to_string(),
            environment_type: EnvironmentType::OnPrem,
            server: Some("http://localhost".to_string()),
            server_instance: Some("BC".to_string()),
            port: None,
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::Windows,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        }
    }

    #[test]
    fn origin_keeps_port_in_server() {
        assert_eq!(
            onprem_origin("https://bc.corp.local:7049", None, 7049).as_deref(),
            Some("https://bc.corp.local:7049")
        );
    }

    #[test]
    fn origin_port_field_wins() {
        assert_eq!(
            onprem_origin("https://bc:1234", Some(7049), 7049).as_deref(),
            Some("https://bc:7049")
        );
    }

    #[test]
    fn origin_defaults_to_7049() {
        // A bare host is https (`server_with_scheme`).
        assert_eq!(
            onprem_origin("bc.corp.local", None, 7049).as_deref(),
            Some("https://bc.corp.local:7049")
        );
    }

    #[test]
    fn dev_packages_url_onprem_minimal() {
        let url = onprem_config().dev_packages_url(&make_dep()).unwrap();
        assert!(
            url.starts_with("http://localhost:7049/BC/dev/packages?"),
            "unexpected URL: {url}"
        );
        // Query params are percent-encoded ("My App" -> "My%20App").
        assert!(url.contains("appName=My%20App"), "unexpected URL: {url}");
        assert!(url.contains("publisher=Acme"), "unexpected URL: {url}");
        assert!(!url.contains("tenant="), "no tenant expected: {url}");
    }

    #[test]
    fn dev_packages_url_onprem_with_port_and_tenant() {
        let mut cfg = onprem_config();
        cfg.port = Some(7049);
        cfg.tenant = Some("default".to_string());
        let url = cfg.dev_packages_url(&make_dep()).unwrap();
        assert!(
            url.starts_with("http://localhost:7049/BC/dev/packages?"),
            "unexpected URL: {url}"
        );
        assert!(url.contains("&tenant=default"), "unexpected URL: {url}");
    }

    #[test]
    fn dev_packages_url_onprem_instance_path_encoded() {
        let mut cfg = onprem_config();
        cfg.server_instance = Some("../admin".to_string());
        let url = cfg.dev_packages_url(&make_dep()).unwrap();
        assert!(
            !url.contains("/../admin/"),
            "instance path components must be percent-encoded: {url}"
        );
        assert!(
            url.contains("%2F") || url.contains("..%2Fadmin") || url.contains("%2E"),
            "instance reserved chars must be encoded: {url}"
        );
    }

    #[test]
    fn dev_packages_url_onprem_missing_instance_returns_none() {
        let mut cfg = onprem_config();
        cfg.server_instance = None;
        assert!(cfg.dev_packages_url(&make_dep()).is_none());
    }

    #[test]
    fn dev_packages_url_onprem_unsafe_server_returns_none() {
        for server in [
            "file:///etc/passwd",
            // A scheme written without slashes reached `is_safe_http_server`'s
            // bare-host branch, which returned true unconditionally.
            "javascript:alert(1)",
            "file:/etc/passwd",
            "localhost:notaport",
        ] {
            let mut cfg = onprem_config();
            cfg.server = Some(server.to_string());
            assert!(
                cfg.dev_packages_url(&make_dep()).is_none(),
                "{server} must be refused"
            );
        }
    }

    #[test]
    fn dev_packages_url_adds_a_scheme_to_a_bare_host() {
        // `build_base_url` prepended a scheme and this did not, so publishing
        // worked and symbol download from the same config failed with
        // `url::Url` reading `bc.example.com` as the scheme.
        let mut cfg = onprem_config();
        cfg.server = Some("bc.example.com".to_string());
        cfg.port = Some(7049);
        let url = cfg.dev_packages_url(&make_dep()).unwrap();
        assert!(
            url.starts_with("https://bc.example.com:7049/BC/dev/packages?"),
            "unexpected URL: {url}"
        );
        assert_eq!(url::Url::parse(&url).unwrap().scheme(), "https");
    }

    /// The credential authorisation reads a bare host as `https`, so the
    /// request has to go there as `https` too. Sending it as `http` put Basic
    /// credentials on the wire for a server the cleartext rule had passed.
    #[test]
    fn a_bare_host_is_sent_as_https() {
        assert_eq!(
            server_with_scheme("bc.corp.example").as_deref(),
            Some("https://bc.corp.example")
        );
        assert_eq!(
            server_with_scheme("bc.corp.example:7049").as_deref(),
            Some("https://bc.corp.example:7049")
        );
        assert_eq!(
            server_with_scheme("http://bc.corp.example").as_deref(),
            Some("http://bc.corp.example"),
            "an explicit http:// is the user's choice and stays"
        );
        assert_eq!(
            server_with_scheme("HTTP://bc.corp.example").as_deref(),
            Some("HTTP://bc.corp.example"),
            "an upper-case scheme is a scheme, not part of a bare host"
        );
    }

    #[test]
    fn one_broken_non_al_configuration_does_not_hide_the_al_one() {
        // VS Code's Java "Attach to Remote Program" snippet writes
        // `"port": "<debug port of debuggee>"` verbatim. `port` is an
        // `Option<u16>` here, so deserializing every configuration before
        // filtering on `type` failed the whole file.
        let dir = make_tempdir("broken-sibling");
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[
                {"name":"Java","type":"java","request":"attach",
                 "port":"<debug port of debuggee>"},
                {"name":"AL","type":"al","environmentType":"Sandbox",
                 "tenant":"contoso","environmentName":"Sandbox"}
            ]}"#,
        )
        .unwrap();

        let file = find_launch_config(&dir)
            .expect("a non-AL configuration must not fail the file")
            .expect("AL config");
        assert_eq!(file.configs.len(), 1);
        assert_eq!(file.configs[0].name, "AL");
    }

    #[test]
    fn a_broken_al_configuration_is_still_an_error() {
        let dir = make_tempdir("broken-al");
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[{"name":"AL","type":"al","port":"nope"}]}"#,
        )
        .unwrap();

        find_launch_config(&dir).expect_err("a malformed AL configuration must be reported");
    }

    #[test]
    fn dev_packages_url_cloud() {
        let cfg = BcServerConfig {
            name: "Cloud".to_string(),
            environment_type: EnvironmentType::Sandbox,
            server: None,
            server_instance: None,
            port: None,
            environment_name: Some("My Sandbox".to_string()),
            tenant: Some("contoso.onmicrosoft.com".to_string()),
            authentication: AuthMethod::AAD,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        };
        let url = cfg.dev_packages_url(&make_dep()).unwrap();
        assert!(
            url.starts_with(
                "https://api.businesscentral.dynamics.com/v2.0/contoso.onmicrosoft.com/My%20Sandbox/dev/packages?"
            ),
            "unexpected URL: {url}"
        );
    }

    #[test]
    fn dev_packages_url_cloud_missing_fields_returns_none() {
        let mut cfg = BcServerConfig {
            name: "Cloud".to_string(),
            environment_type: EnvironmentType::Production,
            server: None,
            server_instance: None,
            port: None,
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::AAD,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        };
        assert!(cfg.dev_packages_url(&make_dep()).is_none());
        cfg.tenant = Some("t".to_string());
        assert!(cfg.dev_packages_url(&make_dep()).is_none());
    }
}
