//! DAP-args parsing and BC connection-string construction for the BC debug client.
//! Split out of the former monolithic `bc_debug.rs` (pure move, no behavior change).

use super::wire::percent_encode_url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakOnError {
    None,
    All,
    ExcludeTry,
}

impl BreakOnError {
    pub const fn enabled(self) -> bool {
        !matches!(self, Self::None)
    }

    pub const fn wire_value(self) -> u8 {
        match self {
            Self::None => 1,
            Self::All => 2,
            Self::ExcludeTry => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakOnRecordWrite {
    None,
    All,
    ExcludeTemporary,
}

impl BreakOnRecordWrite {
    pub const fn enabled(self) -> bool {
        !matches!(self, Self::None)
    }

    pub const fn wire_value(self) -> u8 {
        match self {
            Self::None => 1,
            Self::All => 2,
            Self::ExcludeTemporary => 3,
        }
    }
}

fn parse_break_on_error(value: &serde_json::Value) -> Result<BreakOnError, String> {
    match value {
        serde_json::Value::Bool(false) => Ok(BreakOnError::None),
        serde_json::Value::Bool(true) => Ok(BreakOnError::All),
        serde_json::Value::String(value)
            if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("false") =>
        {
            Ok(BreakOnError::None)
        }
        serde_json::Value::String(value)
            if value.eq_ignore_ascii_case("all") || value.eq_ignore_ascii_case("true") =>
        {
            Ok(BreakOnError::All)
        }
        serde_json::Value::String(value) if value.eq_ignore_ascii_case("excludetry") => {
            Ok(BreakOnError::ExcludeTry)
        }
        _ => Err(
            "breakOnError must be a boolean or one of None, False, All, True, ExcludeTry"
                .to_string(),
        ),
    }
}

fn parse_break_on_record_write(value: &serde_json::Value) -> Result<BreakOnRecordWrite, String> {
    match value {
        serde_json::Value::Bool(false) => Ok(BreakOnRecordWrite::None),
        serde_json::Value::Bool(true) => Ok(BreakOnRecordWrite::All),
        serde_json::Value::String(value)
            if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("false") =>
        {
            Ok(BreakOnRecordWrite::None)
        }
        serde_json::Value::String(value)
            if value.eq_ignore_ascii_case("all") || value.eq_ignore_ascii_case("true") =>
        {
            Ok(BreakOnRecordWrite::All)
        }
        serde_json::Value::String(value) if value.eq_ignore_ascii_case("excludetemporary") => {
            Ok(BreakOnRecordWrite::ExcludeTemporary)
        }
        _ => Err(
            "breakOnRecordWrite must be a boolean or one of None, False, All, True, \
             ExcludeTemporary"
                .to_string(),
        ),
    }
}

fn optional_string(
    args: &serde_json::Value,
    key: &str,
    errors: &mut Vec<String>,
) -> Option<String> {
    match args.get(key) {
        None => None,
        Some(serde_json::Value::String(value)) => Some(value.clone()),
        Some(_) => {
            errors.push(format!("{key} must be a string"));
            None
        }
    }
}

fn optional_bool(args: &serde_json::Value, key: &str, errors: &mut Vec<String>) -> Option<bool> {
    match args.get(key) {
        None => None,
        Some(serde_json::Value::Bool(value)) => Some(*value),
        Some(_) => {
            errors.push(format!("{key} must be a boolean"));
            None
        }
    }
}

fn optional_i64(args: &serde_json::Value, key: &str, errors: &mut Vec<String>) -> Option<i64> {
    match args.get(key) {
        None => None,
        Some(value) => match value.as_i64() {
            Some(value) => Some(value),
            None => {
                errors.push(format!("{key} must be an integer"));
                None
            }
        },
    }
}

fn optional_u64(args: &serde_json::Value, key: &str, errors: &mut Vec<String>) -> Option<u64> {
    match args.get(key) {
        None => None,
        Some(value) => match value.as_u64() {
            Some(value) => Some(value),
            None => {
                errors.push(format!("{key} must be a non-negative integer"));
                None
            }
        },
    }
}

/// Microsoft's `DeploymentConstants.SnapshotServicesPort`.
const SNAPSHOT_SERVICES_PORT: u16 = 7083;

#[derive(Debug, Clone)]
pub struct BcDebugConfig {
    pub server: Option<String>,
    pub server_instance: Option<String>,
    pub port: u16,
    /// Port of the snapshot debugger services on an OnPrem server. `None` means
    /// Microsoft's snapshot services port 7083. Unused for SaaS.
    pub snapshot_port: Option<u16>,
    pub tenant: String,
    /// `tenantPurpose`: the customer issue, which a customer tenant needs.
    pub tenant_purpose: Option<String>,
    pub environment_type: String,
    pub environment_name: Option<String>,
    pub authentication: String,
    pub break_on_error: BreakOnError,
    pub break_on_record_write: BreakOnRecordWrite,
    pub break_on_next: Option<String>,
    /// `sessionId` — a specific BC client session to attach to. `None` (the
    /// schema's `-1` sentinel) means "no specific session", in which case the
    /// `break_on_next` selector decides which upcoming session to break into.
    /// Only consumed by `attach`.
    pub session_id: Option<i64>,
    /// `userId`: the user (name or GUID) whose session `attach` waits for.
    /// Sent as `AttachOptions.UserId` (AttachOptions.cs:27). The snapshot
    /// `capture` request reads the same launch field on its own path.
    pub user_id: Option<String>,
    pub startup_object_type: String,
    pub startup_object_id: i64,
    pub startup_company: Option<String>,
    pub launch_browser: bool,
    pub schema_update_mode: String,
    pub dependency_publishing_option: String,
    /// `allowUnverifiedNative`: a launch may upload a package that only the
    /// native emitter has checked.
    pub allow_unverified_native: bool,
    pub enable_sql_information_debugger: bool,
    pub enable_long_running_sql_statements: bool,
    pub long_running_sql_statements_threshold: u64,
    pub number_of_sql_statements: u64,
    pub accept_invalid_certs: bool,
    #[doc(hidden)]
    pub validation_errors: Vec<String>,
}

impl Default for BcDebugConfig {
    fn default() -> Self {
        Self {
            server: None,
            server_instance: None,
            port: al_bc::launch::DEFAULT_ONPREM_DEV_PORT,
            snapshot_port: None,
            tenant: "default".to_string(),
            tenant_purpose: None,
            environment_type: "Sandbox".to_string(),
            environment_name: None,
            authentication: "MicrosoftEntraID".to_string(),
            break_on_error: BreakOnError::All,
            break_on_record_write: BreakOnRecordWrite::None,
            break_on_next: None,
            session_id: None,
            user_id: None,
            startup_object_type: "Page".to_string(),
            startup_object_id: 22,
            startup_company: None,
            launch_browser: true,
            schema_update_mode: "Synchronize".to_string(),
            dependency_publishing_option: "Default".to_string(),
            allow_unverified_native: false,
            enable_sql_information_debugger: true,
            enable_long_running_sql_statements: true,
            long_running_sql_statements_threshold: 500,
            number_of_sql_statements: 10,
            accept_invalid_certs: false,
            validation_errors: Vec::new(),
        }
    }
}

impl BcDebugConfig {
    pub fn from_dap_args(args: &serde_json::Value) -> Self {
        let mut cfg = Self::default();
        if !args.is_object() {
            cfg.validation_errors
                .push("debug configuration must be a JSON object".to_string());
            return cfg;
        }
        if let Some(value) = optional_string(args, "server", &mut cfg.validation_errors) {
            cfg.server = Some(value);
        }
        if let Some(value) = optional_string(args, "serverInstance", &mut cfg.validation_errors) {
            cfg.server_instance = Some(value);
        }
        if let Some(value) = optional_i64(args, "port", &mut cfg.validation_errors) {
            match u16::try_from(value) {
                Ok(0) | Err(_) => cfg
                    .validation_errors
                    .push("port must be an integer from 1 through 65535".to_string()),
                Ok(port) => cfg.port = port,
            }
        }
        if args.get("port").is_none() {
            if let Some(port) = cfg
                .server
                .as_deref()
                .and_then(al_bc::launch::server_with_scheme)
                .and_then(|s| url::Url::parse(&s).ok())
                .and_then(|u| u.port())
            {
                cfg.port = port;
            }
        }
        if let Some(value) = optional_i64(args, "snapshotPort", &mut cfg.validation_errors) {
            match u16::try_from(value) {
                Ok(0) | Err(_) => cfg
                    .validation_errors
                    .push("snapshotPort must be an integer from 1 through 65535".to_string()),
                Ok(port) => cfg.snapshot_port = Some(port),
            }
        }
        if let Some(value) = optional_string(args, "tenant", &mut cfg.validation_errors) {
            cfg.tenant = value;
        }
        if let Some(value) = optional_string(args, "tenantPurpose", &mut cfg.validation_errors) {
            cfg.tenant_purpose = Some(value);
        }
        if let Some(value) = optional_string(args, "environmentType", &mut cfg.validation_errors) {
            cfg.environment_type = value;
        }
        if let Some(value) = optional_string(args, "environmentName", &mut cfg.validation_errors) {
            cfg.environment_name = Some(value);
        }
        if let Some(value) = optional_string(args, "authentication", &mut cfg.validation_errors) {
            cfg.authentication = value;
        }
        if let Some(v) = args.get("breakOnError") {
            match parse_break_on_error(v) {
                Ok(mode) => cfg.break_on_error = mode,
                Err(error) => cfg.validation_errors.push(error),
            }
        }
        if let Some(v) = args.get("breakOnRecordWrite") {
            match parse_break_on_record_write(v) {
                Ok(mode) => cfg.break_on_record_write = mode,
                Err(error) => cfg.validation_errors.push(error),
            }
        }
        if let Some(value) = optional_string(args, "breakOnNext", &mut cfg.validation_errors) {
            cfg.break_on_next = Some(value);
        }
        if let Some(value) = optional_string(args, "userId", &mut cfg.validation_errors) {
            cfg.user_id = Some(value).filter(|id| !id.is_empty());
        }
        // `sessionId` selects one specific BC client session to attach to. The
        // schema default is `-1` ("no specific session" → use breakOnNext), so
        // map any negative value to None and only carry a real (>= 0) id.
        if let Some(value) = optional_i64(args, "sessionId", &mut cfg.validation_errors) {
            match value {
                -1 => cfg.session_id = None,
                0.. => cfg.session_id = Some(value),
                _ => cfg
                    .validation_errors
                    .push("sessionId must be -1 or a non-negative integer".to_string()),
            }
        }
        if let Some(value) = optional_string(args, "startupObjectType", &mut cfg.validation_errors)
        {
            cfg.startup_object_type = value;
        }
        if let Some(value) = optional_i64(args, "startupObjectId", &mut cfg.validation_errors) {
            if value < 0 {
                cfg.validation_errors
                    .push("startupObjectId must be a non-negative integer".to_string());
            } else {
                cfg.startup_object_id = value;
            }
        }
        if let Some(value) = optional_string(args, "startupCompany", &mut cfg.validation_errors) {
            cfg.startup_company = Some(value);
        }
        if let Some(value) = optional_bool(args, "launchBrowser", &mut cfg.validation_errors) {
            cfg.launch_browser = value;
        }
        if let Some(value) = optional_string(args, "schemaUpdateMode", &mut cfg.validation_errors) {
            cfg.schema_update_mode = value;
        }
        if let Some(value) = optional_string(
            args,
            "dependencyPublishingOption",
            &mut cfg.validation_errors,
        ) {
            cfg.dependency_publishing_option = value;
        }
        if let Some(value) =
            optional_bool(args, "allowUnverifiedNative", &mut cfg.validation_errors)
        {
            cfg.allow_unverified_native = value;
        }
        if let Some(value) = optional_bool(
            args,
            "enableSqlInformationDebugger",
            &mut cfg.validation_errors,
        ) {
            cfg.enable_sql_information_debugger = value;
        }
        if let Some(value) = optional_bool(
            args,
            "enableLongRunningSqlStatements",
            &mut cfg.validation_errors,
        ) {
            cfg.enable_long_running_sql_statements = value;
        }
        if let Some(value) = optional_u64(
            args,
            "longRunningSqlStatementsThreshold",
            &mut cfg.validation_errors,
        ) {
            cfg.long_running_sql_statements_threshold = value;
        }
        if let Some(value) = optional_u64(args, "numberOfSqlStatements", &mut cfg.validation_errors)
        {
            cfg.number_of_sql_statements = value;
        }
        let validate_server_certificate = optional_bool(
            args,
            "validateServerCertificate",
            &mut cfg.validation_errors,
        );
        let accept_invalid_certs =
            optional_bool(args, "acceptInvalidCerts", &mut cfg.validation_errors);
        match (validate_server_certificate, accept_invalid_certs) {
            (Some(validate), Some(accept)) if accept == validate => {
                cfg.validation_errors.push(
                    "acceptInvalidCerts must be the inverse of validateServerCertificate when \
                     both fields are present"
                        .to_string(),
                );
            }
            (Some(validate), _) => cfg.accept_invalid_certs = !validate,
            (None, Some(accept)) => cfg.accept_invalid_certs = accept,
            (None, None) => {}
        }
        cfg
    }

    /// Validate behavior that is specific to this native adapter.
    ///
    /// The Microsoft legacy DAP remains available for Windows and
    /// NavUserPassword authentication. The native REST/SignalR client supports
    /// OAuth bearer authentication only and must fail before attempting an
    /// OAuth flow when a different mode is requested.
    pub fn validate_native(&self) -> Result<(), String> {
        if !self.validation_errors.is_empty() {
            return Err(self.validation_errors.join("; "));
        }
        if !matches!(
            self.authentication.to_ascii_lowercase().as_str(),
            "microsoftentraid" | "aad"
        ) {
            return Err(format!(
                "Native AL DAP does not support authentication mode `{}`. Use \
                 MicrosoftEntraID/AAD, or set al.useOfficialDap=true for the Microsoft \
                 adapter's Windows/UserPassword support.",
                self.authentication
            ));
        }
        if !matches!(
            self.environment_type.to_ascii_lowercase().as_str(),
            "onprem" | "sandbox" | "production"
        ) {
            return Err(format!(
                "environmentType must be OnPrem, Sandbox, or Production; got `{}`",
                self.environment_type
            ));
        }
        if self.environment_type.eq_ignore_ascii_case("OnPrem") {
            if let Some(reason) = self
                .server
                .as_deref()
                .and_then(al_bc::launch::server_refusal)
            {
                return Err(format!("{reason}."));
            }
            al_bc::launch::setting_segment(
                "serverInstance",
                self.server_instance.as_deref().unwrap_or("BC"),
            )?;
        } else {
            self.cloud_segments()?;
        }
        if !matches!(
            self.startup_object_type.to_ascii_lowercase().as_str(),
            "page" | "table" | "report" | "query"
        ) {
            return Err(format!(
                "startupObjectType must be one of Page, Table, Report, Query; got `{}`",
                self.startup_object_type
            ));
        }
        if let Some(break_on_next) = &self.break_on_next {
            let normalized = break_on_next
                .replace([' ', '-', '_'], "")
                .to_ascii_lowercase();
            if !matches!(
                normalized.as_str(),
                "webserviceclient" | "webclient" | "background" | "clientservice" | "agent"
            ) {
                return Err(format!(
                    "breakOnNext must be one of WebServiceClient, WebClient, Background, \
                     ClientService, Agent; got `{break_on_next}`"
                ));
            }
        }
        if !matches!(
            self.schema_update_mode.to_ascii_lowercase().as_str(),
            "synchronize" | "recreate" | "forcesync"
        ) {
            return Err(format!(
                "schemaUpdateMode must be Synchronize, Recreate, or ForceSync; got `{}`",
                self.schema_update_mode
            ));
        }
        if !matches!(
            self.dependency_publishing_option
                .to_ascii_lowercase()
                .as_str(),
            "default" | "ignore" | "strict"
        ) {
            return Err(format!(
                "dependencyPublishingOption must be Default, Ignore, or Strict; got `{}`",
                self.dependency_publishing_option
            ));
        }
        // A cloud connection never defaults the tenant: the default "default"
        // is for an on-premises server only (process-02, publish-symbols-02).
        // Checked here and not in from_dap_args because the EditorServices
        // proxy decides on-premises from the server and authentication after
        // parsing, and an on-premises scenario keeps the default.
        if !self.environment_type.eq_ignore_ascii_case("OnPrem")
            && self.tenant.eq_ignore_ascii_case("default")
        {
            return Err(al_bc::tenant_guard::missing_tenant_message(
                "the cloud debug configuration",
            ));
        }
        Ok(())
    }

    /// Build the base URL prefix for on-prem: `{server}:{port}/{instance}`.
    /// Uses the same pattern as the BC server client.
    pub(crate) fn onprem_base(&self) -> String {
        self.onprem_base_on_port(self.port)
    }

    fn onprem_base_on_port(&self, port: u16) -> String {
        // `port` replaces any port written in `server`, because the snapshot
        // debugger listens on its own port. onprem_origin applies the scheme
        // rule the credential authorisation uses.
        let server = self.server.as_deref().unwrap_or("http://localhost");
        let instance =
            al_bc::launch::instance_segment(self.server_instance.as_deref().unwrap_or("BC"));
        match (
            al_bc::launch::onprem_origin(server, Some(port), port),
            instance,
        ) {
            (Some(origin), Some(instance)) => format!("{origin}/{instance}"),
            _ => al_bc::bc_client::REJECTED_SERVER_BASE_URL.to_string(),
        }
    }

    /// The cloud `tenant` and `environmentName` (default `sandbox`) as path
    /// segments, or the refusal of [`al_bc::launch::setting_segment`] that
    /// names the setting.
    pub(crate) fn cloud_segments(&self) -> Result<(String, String), String> {
        al_bc::launch::cloud_segments(
            &self.tenant,
            self.environment_name.as_deref().unwrap_or("sandbox"),
        )
    }

    /// The cloud environment segment, or `None` with a warning for a value
    /// [`al_bc::launch::setting_segment`] refuses.
    fn environment_segment(&self) -> Option<String> {
        al_bc::launch::setting_segment(
            "environmentName",
            self.environment_name.as_deref().unwrap_or("sandbox"),
        )
        .inspect_err(|reason| tracing::warn!("refusing a request URL: {reason}"))
        .ok()
    }

    pub fn base_url(&self) -> String {
        if self.environment_type.eq_ignore_ascii_case("OnPrem") {
            format!("{}/dev", self.onprem_base())
        } else {
            match self.cloud_segments() {
                Ok((tenant, env)) => {
                    format!("https://api.businesscentral.dynamics.com/v2.0/{tenant}/{env}/dev")
                }
                Err(reason) => {
                    tracing::warn!("refusing a request URL: {reason}");
                    al_bc::bc_client::REJECTED_SERVER_BASE_URL.to_string()
                }
            }
        }
    }

    /// Base URL of the snapshot debugger endpoints, without a trailing slash.
    /// SaaS: `https://api.businesscentral.dynamics.com/v2.0/{env}/snapshotdebugger`
    /// (no tenant segment, the tenant goes in the query). OnPrem:
    /// `{server}:{snapshot port}/{instance}/snapshotdebugger`, where the port
    /// is `snapshot_port` or Microsoft's snapshot services port 7083.
    pub fn snapshot_base_url(&self) -> String {
        if self.environment_type.eq_ignore_ascii_case("OnPrem") {
            let port = self.snapshot_port.unwrap_or(SNAPSHOT_SERVICES_PORT);
            format!("{}/snapshotdebugger", self.onprem_base_on_port(port))
        } else {
            match self.environment_segment() {
                Some(env) => {
                    format!("https://api.businesscentral.dynamics.com/v2.0/{env}/snapshotdebugger")
                }
                None => al_bc::bc_client::REJECTED_SERVER_BASE_URL.to_string(),
            }
        }
    }

    /// Hub URL without query, as Microsoft's adapter builds it.
    /// Cloud: `CloudHttpClientFactory.ResolveServerAddress` (CloudHttpClientFactory.cs:137-158)
    /// gives `https://api.businesscentral.dynamics.com/v2.0/{env}/` with no tenant
    /// segment, `DebugAdapterStartRequestHandler.FindCloudConfig` appends `dev`
    /// (DebugAdapterStartRequestHandler.cs:133-137) and
    /// `HubBasedDebuggerService.OpenConnectionAsync` appends `/DebuggerHub`
    /// (HubBasedDebuggerService.cs:202). On premises it is
    /// `{server}:{port}/{instance}/dev/DebuggerHub` (`:127-131`).
    /// Not modelled: application family and sovereign cloud suffixes, which
    /// `BcDebugConfig` has no fields for.
    pub fn debug_hub_url(&self) -> String {
        if self.environment_type.eq_ignore_ascii_case("OnPrem") {
            format!("{}/dev/DebuggerHub", self.onprem_base())
        } else {
            match self.environment_segment() {
                Some(env) => {
                    format!("https://api.businesscentral.dynamics.com/v2.0/{env}/dev/DebuggerHub")
                }
                None => al_bc::bc_client::REJECTED_SERVER_BASE_URL.to_string(),
            }
        }
    }

    /// Whether the type or the name says this is a Production environment.
    pub fn is_production(&self) -> bool {
        self.environment_type.eq_ignore_ascii_case("Production")
            || self
                .environment_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("Production"))
    }

    /// URL of the hub that runs tests. Unlike [`Self::debug_hub_url`] the cloud
    /// form names the tenant, as [`Self::base_url`] does. A sandbox on BC 29.1
    /// accepts both requests there.
    pub fn test_runner_hub_url(&self) -> String {
        format!("{}/TestRunnerHub", self.base_url())
    }

    /// Query parameters of the hub URL, in the order and under the conditions of
    /// `HubBasedDebuggerService.OpenConnectionAsync` (HubBasedDebuggerService.cs:176-200):
    /// `tenant` (on premises only, `FindOnPremiseConfig`, DebugAdapterStartRequestHandler.cs:130),
    /// `sessionId` when set and not -1, `userid` when non-empty (both come from
    /// the attach options, so only an attach sends them), and `Authentication=<value>`
    /// for a bearer credential (`:199-200`). `deploymentId` (cloud only, `:136`)
    /// is not sent: `BcDebugConfig` has no deployment id. Values are percent
    /// encoded. `negotiate` and the WebSocket both carry them (`HubConnectionOptions.FullUrl`).
    pub fn debug_hub_query(
        &self,
        access_token: &str,
        attaching: bool,
    ) -> Vec<(&'static str, String)> {
        let mut query = Vec::new();
        if self.environment_type.eq_ignore_ascii_case("OnPrem") && !self.tenant.is_empty() {
            query.push(("tenant", percent_encode_url(&self.tenant)));
        }
        if attaching {
            if let Some(session_id) = self.session_id.filter(|id| *id != -1) {
                query.push(("sessionId", session_id.to_string()));
            }
            if let Some(user_id) = self.user_id.as_deref().filter(|id| !id.is_empty()) {
                query.push(("userid", percent_encode_url(user_id)));
            }
        }
        query.push((
            "Authentication",
            percent_encode_url(&format!("Bearer {access_token}")),
        ));
        query
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn cloud_config(tenant: &str, env_name: &str) -> BcDebugConfig {
        BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            tenant: tenant.to_string(),
            environment_name: Some(env_name.to_string()),
            ..BcDebugConfig::default()
        }
    }

    fn onprem_config(server: &str, instance: &str, port: u16) -> BcDebugConfig {
        BcDebugConfig {
            environment_type: "OnPrem".to_string(),
            server: Some(server.to_string()),
            server_instance: Some(instance.to_string()),
            port,
            ..BcDebugConfig::default()
        }
    }

    #[test]
    fn cloud_dot_segments_are_refused_before_any_request() {
        let rejected = al_bc::bc_client::REJECTED_SERVER_BASE_URL;
        for bad in [".", ".."] {
            let env = cloud_config("1b7a9471-d313-4aa4-99e8-7a6c762c8e7d", bad);
            let error = env.validate_native().unwrap_err();
            assert!(error.contains("environmentName"), "{error}");
            assert_eq!(env.base_url(), rejected);
            assert_eq!(env.snapshot_base_url(), rejected);
            assert_eq!(env.debug_hub_url(), rejected);

            let tenant = cloud_config(bad, "Sbx");
            let error = tenant.validate_native().unwrap_err();
            assert!(error.contains("tenant"), "{error}");
            assert_eq!(tenant.base_url(), rejected);
        }
    }

    #[test]
    fn cloud_base_url_includes_tenant() {
        // Cloud URLs include the tenant before the environment name.
        let cfg = cloud_config("mytenant.onmicrosoft.com", "MySandbox");
        let url = cfg.base_url();
        assert!(
            url.contains("mytenant.onmicrosoft.com"),
            "cloud base_url should contain tenant: {url}"
        );
        assert!(
            url.contains("MySandbox"),
            "cloud base_url should contain env name: {url}"
        );
        assert_eq!(
            url,
            "https://api.businesscentral.dynamics.com/v2.0/mytenant.onmicrosoft.com/MySandbox/dev"
        );
    }

    #[test]
    fn cloud_hub_url_has_no_tenant_segment() {
        // CloudHttpClientFactory.cs:137-158 builds `.../v2.0/{env}/` and
        // DebugAdapterStartRequestHandler.cs:133-137 appends `dev`.
        let cfg = cloud_config("contoso.com", "Production");
        let url = cfg.debug_hub_url();
        assert_eq!(
            url,
            "https://api.businesscentral.dynamics.com/v2.0/Production/dev/DebuggerHub"
        );
    }

    #[test]
    fn hub_query_follows_open_connection_async() {
        // HubBasedDebuggerService.cs:176-200: cloud sends no tenant, sessionId
        // and userid only on attach, Authentication last.
        let mut cfg = cloud_config("contoso.com", "Production");
        cfg.session_id = Some(12);
        cfg.user_id = Some("BRAD".to_string());
        let pairs = |cfg: &BcDebugConfig, attaching| {
            cfg.debug_hub_query("tok", attaching)
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pairs(&cfg, true),
            ["sessionId=12", "userid=BRAD", "Authentication=Bearer%20tok"]
        );
        assert_eq!(pairs(&cfg, false), ["Authentication=Bearer%20tok"]);
        cfg.session_id = Some(-1);
        assert_eq!(
            pairs(&cfg, true),
            ["userid=BRAD", "Authentication=Bearer%20tok"],
            "sessionId -1 is not sent"
        );
    }

    #[test]
    fn hub_query_sends_tenant_on_premises_only() {
        let cfg = onprem_config("http://erp.example.com", "BC240", 7050);
        let query = cfg.debug_hub_query("tok", false);
        assert_eq!(query[0], ("tenant", "default".to_string()));
    }

    #[test]
    fn onprem_base_url_includes_port() {
        // On-premises URLs include the configured port.
        let cfg = onprem_config("http://erp.example.com", "BC240", 7050);
        let url = cfg.base_url();
        assert!(
            url.contains(":7050"),
            "on-prem base_url should include custom port: {url}"
        );
        assert_eq!(url, "http://erp.example.com:7050/BC240/dev");
    }

    #[test]
    fn onprem_hub_url_includes_port() {
        let cfg = onprem_config("https://bc.corp.local", "PROD", 9090);
        let url = cfg.debug_hub_url();
        assert_eq!(url, "https://bc.corp.local:9090/PROD/dev/DebuggerHub");
    }

    #[test]
    fn onprem_default_port_still_included() {
        // Default port (7049) should still appear in the URL — always include port
        let cfg = onprem_config("http://localhost", "BC", 7049);
        let url = cfg.base_url();
        assert!(
            url.contains(":7049"),
            "default port should be in URL: {url}"
        );
    }

    #[test]
    fn from_dap_args_rejects_out_of_range_port() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({ "port": 65536 }));
        assert_eq!(
            cfg.port,
            BcDebugConfig::default().port,
            "out-of-range port must not truncate into a valid-looking port"
        );
        assert!(cfg.validate_native().unwrap_err().contains("port"));
    }

    #[test]
    fn port_in_server_is_used_without_port_field() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "environmentType": "OnPrem",
            "server": "https://bc.corp:8049",
            "serverInstance": "BC"
        }));
        assert_eq!(cfg.port, 8049);
        assert!(
            cfg.base_url().starts_with("https://bc.corp:8049/BC/"),
            "{}",
            cfg.base_url()
        );
    }

    #[test]
    fn port_field_wins_over_port_in_server() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "environmentType": "OnPrem",
            "server": "https://bc.corp:8049",
            "serverInstance": "BC",
            "port": 7049
        }));
        assert_eq!(cfg.port, 7049);
        assert!(
            cfg.base_url().starts_with("https://bc.corp:7049/BC/"),
            "{}",
            cfg.base_url()
        );
    }

    #[test]
    fn break_modes_accept_boolean_variants() {
        assert_eq!(
            parse_break_on_error(&serde_json::json!(true)),
            Ok(BreakOnError::All)
        );
        assert_eq!(
            parse_break_on_record_write(&serde_json::json!(false)),
            Ok(BreakOnRecordWrite::None)
        );
    }

    #[test]
    fn break_modes_preserve_every_documented_enum_value() {
        for (value, expected) in [
            ("None", BreakOnError::None),
            ("False", BreakOnError::None),
            ("All", BreakOnError::All),
            ("True", BreakOnError::All),
            ("ExcludeTry", BreakOnError::ExcludeTry),
        ] {
            assert_eq!(
                parse_break_on_error(&serde_json::json!(value)),
                Ok(expected)
            );
        }
        for (value, expected) in [
            ("None", BreakOnRecordWrite::None),
            ("False", BreakOnRecordWrite::None),
            ("All", BreakOnRecordWrite::All),
            ("True", BreakOnRecordWrite::All),
            ("ExcludeTemporary", BreakOnRecordWrite::ExcludeTemporary),
        ] {
            assert_eq!(
                parse_break_on_record_write(&serde_json::json!(value)),
                Ok(expected)
            );
        }
        assert_eq!(BreakOnError::ExcludeTry.wire_value(), 3);
        assert_eq!(BreakOnRecordWrite::ExcludeTemporary.wire_value(), 3);
    }

    #[test]
    fn invalid_break_mode_is_retained_as_a_validation_error() {
        let config = BcDebugConfig::from_dap_args(&serde_json::json!({
            "breakOnError": "Sometimes"
        }));
        assert!(config
            .validate_native()
            .expect_err("invalid mode must be rejected")
            .contains("breakOnError"));
    }

    #[test]
    fn from_dap_args_empty_yields_defaults() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({}));
        let def = BcDebugConfig::default();
        assert_eq!(cfg.port, def.port);
        assert_eq!(cfg.tenant, def.tenant);
        assert_eq!(cfg.environment_type, def.environment_type);
        assert_eq!(cfg.break_on_error, def.break_on_error);
        assert_eq!(cfg.break_on_record_write, def.break_on_record_write);
        assert_eq!(cfg.startup_object_type, def.startup_object_type);
        assert_eq!(cfg.startup_object_id, def.startup_object_id);
        assert_eq!(cfg.accept_invalid_certs, def.accept_invalid_certs);
    }

    #[test]
    fn onprem_server_with_user_information_is_refused_by_name() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "server": "https://bc.corp.local@other.example",
            "environmentType": "OnPrem",
            "authentication": "AAD",
        }));
        let error = cfg
            .validate_native()
            .expect_err("an @ in the server is refused");
        assert!(error.contains("user information"), "{error}");
        assert!(cfg
            .base_url()
            .starts_with(al_bc::bc_client::REJECTED_SERVER_BASE_URL));
    }

    #[test]
    fn onprem_server_instance_stays_one_segment() {
        for (instance, refused) in [("a/b?c#d", false), ("..", true), (".", true)] {
            let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
                "server": "https://bc.corp.local",
                "serverInstance": instance,
                "environmentType": "OnPrem",
                "authentication": "AAD",
            }));
            let base = cfg.base_url();
            if refused {
                assert!(cfg.validate_native().is_err(), "{instance}");
                assert!(
                    base.starts_with(al_bc::bc_client::REJECTED_SERVER_BASE_URL),
                    "{base}"
                );
                continue;
            }
            let url = url::Url::parse(&base).unwrap();
            assert_eq!(url.host_str(), Some("bc.corp.local"), "{base}");
            assert_eq!(url.query(), None, "{base}");
            assert_eq!(url.fragment(), None, "{base}");
            let segments: Vec<&str> = url.path_segments().unwrap().collect();
            assert_eq!(segments, ["a%2Fb%3Fc%23d", "dev"], "{base}");
        }
    }

    #[test]
    fn from_dap_args_maps_all_scalar_fields() {
        let args = serde_json::json!({
            "server": "http://bc.local",
            "serverInstance": "BC240",
            "port": 8080,
            "tenant": "mytenant",
            "environmentType": "OnPrem",
            "environmentName": "Prod",
            "authentication": "AAD",
            "breakOnNext": "WebClient",
            "startupObjectType": "Table",
            "startupObjectId": 18,
            "startupCompany": "CRONUS UK",
            "launchBrowser": false,
            "schemaUpdateMode": "Recreate",
            "dependencyPublishingOption": "Ignore",
            "enableSqlInformationDebugger": false,
            "enableLongRunningSqlStatements": false,
            "longRunningSqlStatementsThreshold": 750,
            "numberOfSqlStatements": 25,
            "validateServerCertificate": false,
        });
        let cfg = BcDebugConfig::from_dap_args(&args);
        assert_eq!(cfg.server.as_deref(), Some("http://bc.local"));
        assert_eq!(cfg.server_instance.as_deref(), Some("BC240"));
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.tenant, "mytenant");
        assert_eq!(cfg.environment_type, "OnPrem");
        assert_eq!(cfg.environment_name.as_deref(), Some("Prod"));
        assert_eq!(cfg.authentication, "AAD");
        assert_eq!(cfg.break_on_next.as_deref(), Some("WebClient"));
        assert_eq!(cfg.startup_object_type, "Table");
        assert_eq!(cfg.startup_object_id, 18);
        assert_eq!(cfg.startup_company.as_deref(), Some("CRONUS UK"));
        assert!(!cfg.launch_browser);
        assert_eq!(cfg.schema_update_mode, "Recreate");
        assert_eq!(cfg.dependency_publishing_option, "Ignore");
        assert!(!cfg.enable_sql_information_debugger);
        assert!(!cfg.enable_long_running_sql_statements);
        assert_eq!(cfg.long_running_sql_statements_threshold, 750);
        assert_eq!(cfg.number_of_sql_statements, 25);
        assert!(cfg.accept_invalid_certs);
        assert!(cfg.validate_native().is_ok());
    }

    #[test]
    fn from_dap_args_parses_user_id_as_a_string() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({ "userId": "BRAD" }));
        assert_eq!(cfg.user_id.as_deref(), Some("BRAD"));
        assert!(cfg.validation_errors.is_empty());
        let bad = BcDebugConfig::from_dap_args(&serde_json::json!({ "userId": 5 }));
        assert!(bad.user_id.is_none());
        assert!(!bad.validation_errors.is_empty());
    }

    #[test]
    fn from_dap_args_parses_session_id() {
        // A real (>= 0) sessionId is carried through as Some.
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({ "sessionId": 42 }));
        assert_eq!(cfg.session_id, Some(42));
        let zero = BcDebugConfig::from_dap_args(&serde_json::json!({ "sessionId": 0 }));
        assert_eq!(zero.session_id, Some(0), "0 is a valid session id");

        // Absent or the schema's -1 sentinel both mean "no specific session".
        assert_eq!(
            BcDebugConfig::from_dap_args(&serde_json::json!({})).session_id,
            None,
            "absent sessionId defaults to None"
        );
        assert_eq!(
            BcDebugConfig::from_dap_args(&serde_json::json!({ "sessionId": -1 })).session_id,
            None,
            "-1 sentinel maps to None (attach via breakOnNext instead)"
        );

        let wrong_type = BcDebugConfig::from_dap_args(&serde_json::json!({ "sessionId": "nope" }));
        assert_eq!(wrong_type.session_id, None);
        assert!(wrong_type
            .validate_native()
            .unwrap_err()
            .contains("sessionId"));

        let below_sentinel = BcDebugConfig::from_dap_args(&serde_json::json!({ "sessionId": -2 }));
        assert!(below_sentinel
            .validate_native()
            .unwrap_err()
            .contains("sessionId"));
    }

    #[test]
    fn from_dap_args_break_flags_accept_bool_and_string() {
        let bool_args = serde_json::json!({
            "breakOnError": false,
            "breakOnRecordWrite": true,
        });
        let cfg = BcDebugConfig::from_dap_args(&bool_args);
        assert_eq!(cfg.break_on_error, BreakOnError::None);
        assert_eq!(cfg.break_on_record_write, BreakOnRecordWrite::All);

        let str_args = serde_json::json!({
            "breakOnError": "none",
            "breakOnRecordWrite": "all",
        });
        let cfg = BcDebugConfig::from_dap_args(&str_args);
        assert_eq!(cfg.break_on_error, BreakOnError::None);
        assert_eq!(cfg.break_on_record_write, BreakOnRecordWrite::All);
    }

    #[test]
    fn from_dap_args_validate_server_certificate_inverts_to_accept_invalid_certs() {
        // accept_invalid_certs is the logical inverse of validateServerCertificate.
        // validateServerCertificate=false → certs NOT validated → accept_invalid_certs=true.
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "validateServerCertificate": false,
        }));
        assert!(
            cfg.accept_invalid_certs,
            "validateServerCertificate=false must enable accept_invalid_certs"
        );

        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "validateServerCertificate": true,
        }));
        assert!(
            !cfg.accept_invalid_certs,
            "validateServerCertificate=true must keep certs validated"
        );

        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "acceptInvalidCerts": true,
        }));
        assert!(
            cfg.accept_invalid_certs,
            "Zed's acceptInvalidCerts spelling must be consumed too"
        );

        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "validateServerCertificate": true,
            "acceptInvalidCerts": true,
        }));
        assert!(cfg
            .validate_native()
            .expect_err("contradictory certificate settings must be rejected")
            .contains("inverse"));
    }

    const CDX_TENANT: &str = "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d";

    #[test]
    fn native_authentication_accepts_oauth_and_rejects_legacy_modes_before_network_io() {
        for mode in ["MicrosoftEntraID", "AAD"] {
            let config = BcDebugConfig::from_dap_args(&serde_json::json!({
                "authentication": mode,
                "tenant": CDX_TENANT,
            }));
            assert!(config.validate_native().is_ok(), "{mode}");
        }
        for mode in ["Windows", "UserPassword"] {
            let config = BcDebugConfig::from_dap_args(&serde_json::json!({
                "authentication": mode
            }));
            let error = config
                .validate_native()
                .expect_err("unsupported native mode must fail");
            assert!(error.contains(mode));
            assert!(error.contains("al.useOfficialDap=true"));
        }
    }

    #[test]
    fn from_dap_args_rejects_wrong_typed_values() {
        let cfg = BcDebugConfig::from_dap_args(&serde_json::json!({
            "port": "not-a-number",
            "startupObjectId": "nope",
            "server": 123,
            "launchBrowser": "yes",
            "enableSqlInformationDebugger": 1,
            "enableLongRunningSqlStatements": null,
            "longRunningSqlStatementsThreshold": 1.5,
            "numberOfSqlStatements": -1,
        }));
        let def = BcDebugConfig::default();
        assert_eq!(cfg.port, def.port);
        assert_eq!(cfg.startup_object_id, def.startup_object_id);
        assert_eq!(cfg.server, def.server);
        let error = cfg
            .validate_native()
            .expect_err("every schema type mismatch must fail closed");
        for field in [
            "port",
            "startupObjectId",
            "server",
            "launchBrowser",
            "enableSqlInformationDebugger",
            "enableLongRunningSqlStatements",
            "longRunningSqlStatementsThreshold",
            "numberOfSqlStatements",
        ] {
            assert!(error.contains(field), "missing {field} in: {error}");
        }
    }

    #[test]
    fn native_validation_rejects_unknown_enum_values_and_non_object_args() {
        for (field, value) in [
            ("environmentType", "Container"),
            ("startupObjectType", "Codeunit"),
            ("breakOnNext", "RecordWrite"),
            ("schemaUpdateMode", "Merge"),
            ("dependencyPublishingOption", "Lenient"),
        ] {
            let config = BcDebugConfig::from_dap_args(&serde_json::json!({
                (field): value,
                "tenant": CDX_TENANT,
            }));
            let error = config
                .validate_native()
                .expect_err("unknown enum must fail");
            assert!(error.contains(field), "missing {field} in: {error}");
        }

        let config = BcDebugConfig::from_dap_args(&serde_json::json!(["not", "an", "object"]));
        assert!(config
            .validate_native()
            .unwrap_err()
            .contains("JSON object"));
    }

    #[test]
    fn every_advertised_debug_schema_field_has_an_owner() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../debug_adapter_schemas/al.json"))
                .expect("debug adapter schema must be valid JSON");
        let actual = schema["properties"]
            .as_object()
            .expect("debug adapter schema must expose properties")
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();

        // Zed consumes these before it starts the adapter. Every other field is
        // parsed above and consumed by the native debug session.
        let zed_owned = ["adapter", "build", "label", "request"];
        let native_owned = [
            "acceptInvalidCerts",
            "allowProduction",
            "allowUnverifiedNative",
            "authentication",
            "breakOnError",
            "breakOnNext",
            "breakOnRecordWrite",
            "dependencyPublishingOption",
            "enableLongRunningSqlStatements",
            "enableSqlInformationDebugger",
            "environmentName",
            "environmentType",
            "launchBrowser",
            "longRunningSqlStatementsThreshold",
            "numberOfSqlStatements",
            "port",
            "schemaUpdateMode",
            "server",
            "serverInstance",
            "sessionId",
            "snapshot",
            "snapshotFileName",
            "snapshotOutputPath",
            "snapshotPort",
            "snapshotVerbosity",
            "startupCompany",
            "startupObjectId",
            "startupObjectType",
            "tenant",
            "tenantPurpose",
            "userId",
            "validateServerCertificate",
        ];
        let owned = zed_owned
            .into_iter()
            .chain(native_owned)
            .collect::<BTreeSet<_>>();

        assert_eq!(
            actual, owned,
            "schema fields must never advertise native no-ops"
        );
    }

    /// Fields `from_dap_args` reads but the schema does not declare, with the
    /// reason each is deliberately undeclared. An entry here gets no
    /// completion, no description and no validation signal in `.zed/debug.json`,
    /// so adding one is a decision, not a default. None today.
    const UNDECLARED_BY_DESIGN: [&str; 0] = [];

    /// Collect every literal key `from_dap_args` looks up in the DAP argument
    /// object: `optional_*(args, "key", …)` and `args.get("key")`.
    fn keys_read_by_from_dap_args(source: &str) -> BTreeSet<&str> {
        let start = source
            .find("pub fn from_dap_args")
            .expect("from_dap_args must exist");
        // The function body ends at the first `\n    }\n` after it, which is the
        // closing brace of an `impl`-level fn (four-space indent).
        let end = start
            + source[start..]
                .find("\n    }\n")
                .expect("from_dap_args must be closed at impl indentation");
        let body = &source[start..end];

        let mut keys = BTreeSet::new();
        for (marker, rest_after_marker) in [("args,", true), ("args.get(", false)] {
            let mut cursor = 0usize;
            while let Some(hit) = body[cursor..].find(marker) {
                let after = cursor + hit + marker.len();
                cursor = after;
                let mut tail = &body[after..];
                if rest_after_marker {
                    tail = tail.trim_start();
                }
                let Some(quoted) = tail.strip_prefix('"') else {
                    continue;
                };
                let Some(close) = quoted.find('"') else {
                    continue;
                };
                keys.insert(&quoted[..close]);
            }
        }
        assert!(
            keys.len() > 20,
            "the key scanner found only {} keys, so it no longer matches how \
             from_dap_args reads its arguments",
            keys.len()
        );
        keys
    }

    #[test]
    fn every_field_from_dap_args_reads_is_declared_by_the_debug_schema() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../debug_adapter_schemas/al.json"))
                .expect("debug adapter schema must be valid JSON");
        let declared = schema["properties"]
            .as_object()
            .expect("debug adapter schema must expose properties")
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();

        let read = keys_read_by_from_dap_args(include_str!("session_config.rs"));
        let exempt = UNDECLARED_BY_DESIGN.into_iter().collect::<BTreeSet<_>>();

        let undeclared = read
            .difference(&declared)
            .filter(|key| !exempt.contains(*key))
            .copied()
            .collect::<Vec<_>>();

        assert!(
            undeclared.is_empty(),
            "from_dap_args reads {undeclared:?}, which debug_adapter_schemas/al.json does not \
             declare. The schema has no additionalProperties: false, so an undeclared field \
             takes effect in .zed/debug.json with no completion, no description and no \
             validation error. Declare it, or add it to UNDECLARED_BY_DESIGN with a reason."
        );
    }

    #[test]
    fn onprem_base_uses_localhost_and_bc_defaults() {
        let cfg = BcDebugConfig {
            environment_type: "OnPrem".to_string(),
            port: 7049,
            ..BcDebugConfig::default()
        };
        assert_eq!(cfg.base_url(), "http://localhost:7049/BC/dev");
        assert_eq!(
            cfg.debug_hub_url(),
            "http://localhost:7049/BC/dev/DebuggerHub"
        );
    }

    /// The authorisation reads a bare host as `https`, so the session has to
    /// connect to it as `https`. It used to build `bc.local:7049/BC`, which is
    /// no URL at all.
    #[test]
    fn onprem_base_sends_a_bare_host_as_https() {
        let cfg = onprem_config("bc.local", "BC", 7049);
        assert_eq!(cfg.base_url(), "https://bc.local:7049/BC/dev");
    }

    #[test]
    fn onprem_base_trims_trailing_slash_on_server() {
        let cfg = onprem_config("http://bc.local/", "BC", 7049);
        assert_eq!(cfg.base_url(), "http://bc.local:7049/BC/dev");
    }

    #[test]
    fn snapshot_base_uses_snapshot_port_not_server_port() {
        let mut cfg = onprem_config("https://bc.corp.local:7049", "BC", 7049);
        cfg.snapshot_port = Some(7083);
        let base = cfg.snapshot_base_url();
        assert!(base.starts_with("https://bc.corp.local:7083/"), "{base}");
        assert!(!base.contains("7049"), "{base}");
    }

    #[test]
    fn cloud_base_url_defaults_environment_name_to_sandbox() {
        let cfg = BcDebugConfig {
            environment_type: "Sandbox".to_string(),
            tenant: "t".to_string(),
            environment_name: None,
            ..BcDebugConfig::default()
        };
        assert_eq!(
            cfg.base_url(),
            "https://api.businesscentral.dynamics.com/v2.0/t/sandbox/dev"
        );
    }

    #[test]
    fn cloud_url_percent_encodes_tenant_and_env() {
        // Special characters in tenant / env name are percent-encoded so the
        // URL stays valid (space → %20).
        let cfg = cloud_config("my tenant", "My Env");
        let url = cfg.base_url();
        assert!(url.contains("my%20tenant"), "tenant encoded: {url}");
        assert!(url.contains("My%20Env"), "env encoded: {url}");
    }
}
