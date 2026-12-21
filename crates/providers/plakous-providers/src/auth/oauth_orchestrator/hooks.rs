//! Dialect hooks for the claimed OAuth refresh/revoke orchestrator.

use std::future::Future;

use crate::transport::{ExchangeControl, Request as HttpRequest};

use super::CredentialRefreshObserver;
use crate::auth::{
    ClaimedHttpError, ClaimedHttpResponse, CredentialFence, CredentialRecord, PrivateStoreError,
    RefreshClaim, SecretBytes,
};

/// How to dispose of an unstarted claim when request construction fails.
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum BuildRequestFailure<E> {
    /// Drop the claim and leave the durable Unknown quarantine in place.
    ///
    /// Use for corrupt payloads or binding mismatches discovered after the
    /// claim was taken (the old generation is already Unknown).
    LeaveQuarantined(E),
    /// Restore the pre-claim record via
    /// [`PrivateCredentialStore::restore_refresh_definitely_not_started`].
    ///
    /// Use only when provider I/O definitely did not start (local encode /
    /// header / request-build / pre-dispatch failures).
    Restore(E),
}
pub(crate) trait ExchangeDialect {
    /// Dialect error type (redaction-safe).
    type Error;
    /// State carried from claim payload through response validation.
    type Prepared: Send;
    type Validated: Send + 'static;
    fn build(
        &mut self,
        claim: &RefreshClaim,
    ) -> Result<(Self::Prepared, HttpRequest), BuildRequestFailure<Self::Error>>;

    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Deadline / transport cancellation for the claimed exchange.
    fn exchange_control(&mut self) -> ExchangeControl;

    fn validate(
        &mut self,
        prepared: Self::Prepared,
        response: &mut ClaimedHttpResponse,
    ) -> impl Future<Output = Result<Self::Validated, Self::Error>> + Send;
    fn map_claimed_http_error(&mut self, error: ClaimedHttpError) -> Self::Error;

    /// Map a bare private-store failure.
    fn map_store_error(&mut self, error: PrivateStoreError) -> Self::Error;
    fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        None
    }

    /// Whether a started exchange that failed retryably (a transport error,
    /// 408/429/5xx with a complete body, or a 2xx that failed validation)
    /// restores Ready at the claimed generation. Default keeps Unknown, so
    /// a revoke never publishes Ready.
    fn restores_ready(&self, error: &Self::Error) -> bool {
        let _ = error;
        false
    }

    /// Optional non-reclaimable payload persisted onto the active Unknown claim
    /// before dispatch so any failed post-rotation write leaves the durable
    /// Unknown record unable to replay a superseded grant.
    fn quarantine_before_dispatch(&self, prepared: &Self::Prepared) -> Option<SecretBytes> {
        let _ = prepared;
        None
    }
}

pub(crate) trait ClaimedRefreshHooks: ExchangeDialect<Validated = CredentialRecord> {
    fn fence_needing_refresh(
        &mut self,
    ) -> impl Future<Output = Result<Option<CredentialFence>, Self::Error>> + Send;
    fn reclaim_unknown_refresh(&self) -> bool {
        false
    }
}

pub(crate) trait ClaimedRevokeHooks: ExchangeDialect<Prepared = (), Validated = ()> {
    fn fence_to_revoke(
        &mut self,
    ) -> impl Future<Output = Result<CredentialFence, Self::Error>> + Send;
}
