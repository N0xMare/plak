//! Shared claimed-refresh ladder.

use std::time::Instant;

use crate::transport::Client as HttpClient;

use super::ClaimBackoff;
use super::hooks::ClaimedRefreshHooks;
use crate::auth::{PrivateCredentialStore, PrivateStoreError};

/// Run the shared claimed-refresh ladder for one dialect.
///
/// Ladder: profile check → needs-refresh → begin-refresh → build request →
/// authorize-dispatch → execute-claimed-http → validate → complete (or
/// quarantine on any post-start failure).
///
/// Requires a Tokio runtime with its blocking pool and time driver enabled.
///
/// # Errors
///
/// Propagates dialect-mapped failures. Post-start failures leave the durable
/// generation quarantined Unknown unless complete succeeds.
pub async fn run_claimed_refresh<H>(
    store: &PrivateCredentialStore,
    client: &HttpClient,
    hooks: &mut H,
) -> Result<(), H::Error>
where
    H: ClaimedRefreshHooks,
{
    hooks.check_profile().await?;
    let Some(mut fence) = hooks.fence_needing_refresh().await? else {
        return Ok(());
    };
    let started = Instant::now();
    let mut backoff = ClaimBackoff::new();
    let claim = loop {
        match store
            .try_begin_claim(&fence, hooks.reclaim_unknown_refresh())
            .await
        {
            Ok(claim) => break claim,
            Err(PrivateStoreError::FenceMismatch) => match hooks.fence_needing_refresh().await? {
                Some(next) => fence = next,
                None => return Ok(()),
            },
            Err(PrivateStoreError::StoreBusy) => {}
            Err(error) => return Err(hooks.map_store_error(error)),
        }
        if !backoff.retry().await {
            return Err(hooks.map_store_error(PrivateStoreError::StoreBusy));
        }
    };
    super::operation::run(
        store,
        client,
        claim,
        hooks,
        started,
        PrivateCredentialStore::complete_claimed_http,
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
