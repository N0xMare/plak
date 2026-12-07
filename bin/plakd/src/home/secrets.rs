//! The product home's secret files. The API-key store and the named secret
//! shelves live in `plakd-accounts`, which the credential gateway shares;
//! this module adds the product's run admission and the hosted MCP view.

pub use plakd_accounts::secrets::*;

use crate::home::paths::{PlakPaths, SecretShelf};

impl plakd_accounts::home::SecretHome for PlakPaths {
    fn home(&self) -> &std::path::Path {
        PlakPaths::home(self)
    }

    fn ensure_layout(&self) -> Result<(), String> {
        PlakPaths::ensure_layout(self)
    }
}

/// Refuses a run whose API key is not configured, before any model is built,
/// with an authentication failure (exit 3) that names the fix.
pub fn require_api_key(paths: &PlakPaths, account: &str) -> crate::hosted::error::CliResult<()> {
    use crate::hosted::error::{CliFailure, CliFailureKind};
    match resolve_api_key(paths, account) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(CliFailure::classified(
            CliFailureKind::Auth,
            missing_api_key_message(account),
        )),
        Err(message) => Err(CliFailure::classified(CliFailureKind::Auth, message)),
    }
}

/// The named-secret store as hosting reads it: each MCP server spawn asks
/// for the secrets its definition names.
pub struct ProductNamedSecrets {
    paths: PlakPaths,
}

impl ProductNamedSecrets {
    #[must_use]
    pub fn shared(paths: &PlakPaths) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            paths: paths.clone(),
        })
    }
}

impl crate::hosted::mcp_binding::NamedSecrets for ProductNamedSecrets {
    fn read(
        &self,
        name: &str,
    ) -> Result<Option<crate::hosted::mcp_binding::NamedSecretValue>, String> {
        Ok(read_named_secret(&self.paths, name)?.map(|secret| {
            crate::hosted::mcp_binding::NamedSecretValue::new(secret.expose_secret().to_owned())
        }))
    }

    fn read_runner(
        &self,
        name: &str,
    ) -> Result<Option<crate::hosted::mcp_binding::NamedSecretValue>, String> {
        Ok(
            read_shelf_secret(&self.paths, SecretShelf::Runner, name)?.map(|secret| {
                crate::hosted::mcp_binding::NamedSecretValue::new(secret.expose_secret().to_owned())
            }),
        )
    }
}

#[cfg(feature = "web")]
pub(crate) mod observation;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
