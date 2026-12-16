//! Shared claimed-revoke ladder.

use std::time::Instant;

use crate::transport::Client as HttpClient;

use super::ClaimBackoff;
use super::hooks::ClaimedRevokeHooks;
use crate::auth::{PrivateCredentialStore, PrivateStoreError};

/// Run the shared claimed-revoke ladder for one dialect.
///
/// Ladder: profile check → fence → begin-refresh (claim) → build revoke request →
/// execute-claimed-http → accept response → revoke tombstone (or quarantine).
///
/// Requires a Tokio runtime with its blocking pool and time driver enabled.
///
/// # Errors
///
/// Propagates dialect-mapped failures. Post-start failures leave the durable
/// generation quarantined Unknown unless revoke succeeds.
pub async fn run_claimed_revoke<H>(
    store: &PrivateCredentialStore,
    client: &HttpClient,
    hooks: &mut H,
) -> Result<H::Output, H::Error>
where
    H: ClaimedRevokeHooks,
{
    hooks.check_profile().await?;
    let mut fence = hooks.fence_to_revoke().await?;
    let started = Instant::now();
    let mut backoff = ClaimBackoff::new();
    let mut reread = false;
    let claim = loop {
        match store.try_begin_claim(&fence, false).await {
            Ok(claim) => break claim,
            Err(PrivateStoreError::FenceMismatch) if !reread => {
                if !backoff.retry().await {
                    return Err(hooks.map_store_error(PrivateStoreError::StoreBusy));
                }
                let next = hooks.fence_to_revoke().await?;
                if next.account_binding() != fence.account_binding() {
                    return Err(hooks.map_store_error(PrivateStoreError::ForeignAccount));
                }
                fence = next;
                reread = true;
            }
            Err(PrivateStoreError::StoreBusy) if backoff.retry().await => {}
            Err(PrivateStoreError::FenceMismatch) => {
                return Err(hooks.map_store_error(PrivateStoreError::StoreBusy));
            }
            Err(error) => return Err(hooks.map_store_error(error)),
        }
    };
    let generation = super::operation::run(
        store,
        client,
        claim,
        hooks,
        started,
        |store, response, ()| store.logout_claimed_http(response),
    )
    .await?;
    hooks.output_from_revoked(generation)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
