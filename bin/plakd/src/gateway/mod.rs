//! The plakd credential gateway. The service, its admin verbs and the
//! account worker live in `plakd-gateway`; this module composes them with
//! the product: the configured compatible endpoint's custody, credential
//! telemetry, `[gateway]` in `config.toml`, the user service unit, and the
//! account commands a configured gateway answers.

mod cli_cmd;
mod compat_custody;
mod install;
mod remote_account;
mod route_custody;
mod subscription_custody;

pub(crate) use cli_cmd::{doctor_line, execute};
pub(crate) use install::{GatewayUnit, SYSTEMD_UNIT, launchd_start};
#[cfg(test)]
pub(crate) use plakd_gateway::server_config;
pub(crate) use plakd_gateway::{
    AdminLink, GatewayAddress, GatewayUnavailable, ServerConfig, address, client, default_socket,
    verify_holder,
};
pub(crate) use remote_account::{is_account_command, try_remote_account};
pub(crate) use route_custody::{HostCustody, admin_link_for_cli, credential_status};

use crate::home::paths::PlakPaths;

/// `home` as the gateway crate holds it.
pub(crate) fn account_home(home: &PlakPaths) -> plakd_gateway::AccountHome {
    plakd_gateway::AccountHome::new(home.home().to_path_buf())
}

/// How plakd composes the service: the configured compatible endpoint's
/// custody, and credential telemetry installed before the first refresh.
pub(crate) fn composition(home: &PlakPaths) -> plakd_gateway::Composition {
    let telemetry_home = home.clone();
    let mut telemetry = None;
    plakd_gateway::Composition {
        custody: Some(std::sync::Arc::new(compat_custody::CompatCustody::new(
            home.clone(),
        ))),
        before_refresh: Some(Box::new(move || {
            if telemetry.is_none() {
                telemetry =
                    crate::telemetry_sink::install_product_credential_telemetry(&telemetry_home);
            }
        })),
    }
}

/// Runs `plakd gateway serve` until a signal or an admin drain.
pub(crate) fn serve(home: &PlakPaths) -> Result<(), String> {
    plakd_gateway::serve(&account_home(home), composition(home))
}

pub(crate) fn validate_client_config(
    config: &crate::product_config::ProductConfig,
) -> Result<(), String> {
    if let Some(address) = config.gateway_address.as_deref() {
        address::parse(address, config.gateway_allow_non_tailnet)
            .map_err(|error| format!("gateway.address: {error}"))?;
    }
    if let Some(path) = config.gateway_key_file.as_deref() {
        address::absolute_file(std::path::Path::new(path))
            .map_err(|error| format!("gateway.key_file: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod adoption_tests;
#[cfg(test)]
#[path = "../../tests/integration/support/gateway_seed.rs"]
pub(crate) mod gateway_seed;
#[cfg(test)]
pub(crate) mod test_service;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod continuity_tests;

#[cfg(test)]
mod account_choice_tests;
