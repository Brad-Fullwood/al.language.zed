//! `--ask-tenant`: the tenant GUID and purpose typed on the terminal.
//!
//! Standard route checked: Zed task variables and the task modal. A task can
//! only read `$ZED_*` variables, and the modal edits a whole command, so a
//! shipped task has no way to ask for a value. The terminal the task runs in
//! can.

use al_bc::launch::{BcServerConfig, EnvironmentType};
use al_bc::tenant_guard;

use super::project_root;
use super::terminal::ask;

const TENANT_QUESTION: &str = "\
This project's launch configuration connects to a Business Central cloud tenant.
Tenant GUID, in full (empty for an on-premises configuration): ";

const PURPOSE_QUESTION: &str = "\
This is a customer tenant. Name the customer issue this work is for: ";

/// The tenant and purpose to run with: those on the command line, else the
/// ones typed on the terminal. The guard checks them as it checks arguments.
/// Without a terminal or an answer they stay empty and the guard refuses.
pub fn fill_in(
    tenant: Option<String>,
    purpose: Option<String>,
) -> (Option<String>, Option<String>) {
    let configs = configurations();
    if tenant.is_some() || !configs.iter().any(is_cloud) {
        return (tenant, purpose);
    }
    let tenant = answer(TENANT_QUESTION);
    let purpose = purpose.or_else(|| {
        tenant
            .as_deref()
            .filter(|tenant| names_tenant(&configs, tenant))
            .filter(|tenant| tenant_guard::purpose_required(tenant))
            .and_then(|_| answer(PURPOSE_QUESTION))
    });
    (tenant, purpose)
}

fn answer(question: &str) -> Option<String> {
    ask(question).ok().filter(|line| !line.is_empty())
}

/// A project or launch file that cannot be read is reported by the command.
fn configurations() -> Vec<BcServerConfig> {
    project_root(None)
        .ok()
        .and_then(|root| al_bc::launch::find_launch_config(&root).ok().flatten())
        .map(|file| file.configs)
        .unwrap_or_default()
}

fn is_cloud(config: &BcServerConfig) -> bool {
    !matches!(config.environment_type, EnvironmentType::OnPrem)
}

fn names_tenant(configs: &[BcServerConfig], tenant: &str) -> bool {
    configs
        .iter()
        .filter_map(|config| config.tenant.as_deref())
        .any(|configured| configured.trim().eq_ignore_ascii_case(tenant))
}
