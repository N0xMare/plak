//! Where admin verbs go, and how a caller tells an absent gateway from one
//! that holds another store.

use std::path::Path;

use plakd_accounts::home::SecretHome;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};

use super::address::GatewayAddress;
use super::server_config::ServerConfig;

/// Where admin verbs go. This does not connect.
pub struct AdminLink {
    pub address: GatewayAddress,
    key: Option<zeroize::Zeroizing<String>>,
}

impl AdminLink {
    /// A gateway at `address`, presenting caller `key` when given.
    #[must_use]
    pub const fn new(address: GatewayAddress, key: Option<zeroize::Zeroizing<String>>) -> Self {
        Self { address, key }
    }

    /// This home's own service, as its local administrator.
    #[must_use]
    pub const fn local_service(address: GatewayAddress) -> Self {
        Self { address, key: None }
    }

    /// The service `home`'s `gateway.toml` describes.
    ///
    /// # Errors
    /// The file does not read, or names a state root that is not the host
    /// state home.
    pub fn local(home: &dyn SecretHome) -> Result<Self, String> {
        let config = ServerConfig::load(home)?;
        ServerConfig::require_host_state_root(&config.state_root)?;
        Ok(Self::local_service(GatewayAddress::Unix(config.socket)))
    }

    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref().map(String::as_str)
    }

    /// One admin call.
    ///
    /// # Errors
    /// The gateway did not answer or answered malformed.
    pub fn call(&self, request: &impl serde::Serialize) -> Result<AdminResponse, String> {
        super::client::admin(&self.address, self.key(), request)
            .map_err(|failure| failure.to_string())
    }

    /// The gateway's account roster.
    ///
    /// # Errors
    /// The gateway refused or did not answer.
    pub fn accounts(&self) -> Result<Vec<String>, String> {
        match self.call(&AdminRequest::List {})? {
            AdminResponse::Accounts { accounts } => Ok(accounts
                .into_iter()
                .map(|account| account.as_str().to_owned())
                .collect()),
            AdminResponse::Refused { refusal } => Err(format!(
                "the gateway refused the account roster: {refusal:?}"
            )),
            _ => Err("the gateway answered the account roster read unexpectedly".to_owned()),
        }
    }

    /// One account's facts from the gateway's admin status; `None` when the
    /// gateway does not know the account.
    ///
    /// # Errors
    /// The gateway refused or did not answer.
    pub fn status(
        &self,
        account: &str,
    ) -> Result<Option<plakous::gateway::protocol::facts::AccountFacts>, String> {
        let gateway_account = plakous::gateway::protocol::GatewayAccount::new(account.to_owned())
            .map_err(|error| error.to_string())?;
        match self.call(&AdminRequest::Status {
            accounts: vec![gateway_account],
        })? {
            AdminResponse::Status { rows } => Ok(rows
                .into_iter()
                .map(|row| row.facts)
                .find(|facts| facts.account.as_str() == account)),
            AdminResponse::Refused { refusal } => {
                Err(format!("the gateway refused status: {refusal:?}"))
            }
            _ => Err("the gateway returned an unexpected status response".to_owned()),
        }
    }
}

/// Why no gateway answers.
pub enum GatewayUnavailable<'a> {
    MissingAddress,
    Unreachable(&'a GatewayAddress),
    CustodyCall,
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
            Self::MissingAddress => formatter.write_str(
                "set [gateway] address and start the service; run `plakd gateway install` for a local gateway",
            ),
            Self::CustodyCall => formatter.write_str(
                "the configured gateway did not answer; start its service (run `plakd gateway install` if the local service is absent)",
            ),
            Self::Unreachable(address @ GatewayAddress::Unix(_)) => write!(
                formatter,
                "cannot reach {}; start the gateway service (install it with `plakd gateway install` if absent)",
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
