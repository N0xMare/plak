//! Where admin verbs go, and how a caller tells an absent gateway from one
//! that holds another store.

use std::path::Path;

use plakd_accounts::home::SecretHome;

use super::address::GatewayAddress;
use super::server_config::ServerConfig;

/// Where this home's own service listens, as its `gateway.toml` describes;
/// the operator verbs reach it as its local administrator. This does not
/// connect.
///
/// # Errors
/// The file does not read, or names a state root that is not the host
/// state home.
pub fn local_address(home: &dyn SecretHome) -> Result<GatewayAddress, String> {
    let config = ServerConfig::load(home)?;
    ServerConfig::require_host_state_root(&config.state_root)?;
    Ok(GatewayAddress::Unix(config.socket))
}

/// Why no gateway answers.
pub enum GatewayUnavailable<'a> {
    Unreachable(&'a GatewayAddress),
}

impl GatewayUnavailable<'_> {
    #[must_use]
    pub fn failure(&self) -> crate::Failure {
        crate::Failure::unavailable(self.to_string())
    }
}

impl std::fmt::Display for GatewayUnavailable<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("gateway_unavailable: ")?;
        match self {
            Self::Unreachable(address @ GatewayAddress::Unix(_)) => write!(
                formatter,
                "cannot reach {}; start the gateway service with `plak-gateway serve`",
                address.label(),
            ),
            Self::Unreachable(address @ GatewayAddress::Tcp(_)) => write!(
                formatter,
                "cannot reach {}; start the gateway service on that machine",
                address.label(),
            ),
        }
    }
}

/// False means a Unix listener is not yet advertised; a different socket is a refusal.
///
/// # Errors
/// The holder serves another socket, or its lock cannot be read.
pub fn verify_holder(address: &GatewayAddress, state_home: &Path) -> Result<bool, String> {
    let GatewayAddress::Unix(socket) = address else {
        return Ok(true);
    };
    let lock = super::holder::lock_path(state_home);
    match super::holder::advertised_socket(&lock) {
        Ok(Some(found)) if &found == socket => Ok(true),
        Ok(Some(found)) => Err(format!(
            "the gateway holding {} serves {}, not the configured {}; point [gateway] address at that socket or set gateway.toml socket and state_root for this home",
            lock.display(),
            found.display(),
            socket.display(),
        )),
        Ok(None) => Ok(false),
        Err(error) if super::holder::is_busy(&error) => Ok(false),
        Err(error) => Err(format!(
            "cannot read the credential holder at {}: {error}",
            lock.display()
        )),
    }
}
