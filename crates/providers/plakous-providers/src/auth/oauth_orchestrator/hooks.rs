//! Dialect hooks for the claimed OAuth refresh/revoke orchestrator.

use std::future::Future;

use crate::transport::{Client as HttpClient, ExchangeControl, Request as HttpRequest};

pub use super::portable::{
    CredentialRefreshDetail, CredentialRefreshEvent, CredentialRefreshFailureClass,
    CredentialRefreshFailureReason, CredentialRefreshObserver, CredentialRefreshPhase,
    HttpStatusClass,
};
use crate::auth::{
    ClaimedHttpError, ClaimedHttpResponse, CredentialFence, CredentialGeneration, CredentialRecord,
    PrivateCredentialStore, PrivateStoreError, RefreshClaim,
};

/// How to dispose of an unstarted claim when request construction fails.
#[derive(Debug)]
#[non_exhaustive]
pub enum BuildRequestFailure<E> {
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
pub trait ExchangeDialect {
    /// Dialect error type (redaction-safe).
    type Error;
    /// State carried from claim payload through response validation.
    type Prepared: Send;
    type Validated: Send + 'static;
    fn check_profile(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn build(
        &mut self,
        claim: &RefreshClaim,
    ) -> Result<(Self::Prepared, HttpRequest), BuildRequestFailure<Self::Error>>;

    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Deadline / transport cancellation for the claimed exchange.
    fn exchange_control(&mut self) -> ExchangeControl;

    fn execute_claimed(
        &mut self,
        store: &PrivateCredentialStore,
        client: &HttpClient,
        claim: RefreshClaim,
        request: HttpRequest,
        control: ExchangeControl,
    ) -> impl Future<Output = Result<ClaimedHttpResponse, ClaimedHttpError>> + Send {
        async move {
            store
                .execute_claimed_http(claim, client, request, control)
                .await
        }
    }

    fn validate(
        &mut self,
        prepared: Self::Prepared,
        response: &mut ClaimedHttpResponse,
    ) -> impl Future<Output = Result<Self::Validated, Self::Error>> + Send;
    fn recheck_profile_before_complete(
        &mut self,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }
    fn map_claimed_http_error(
        &mut self,
        store: &PrivateCredentialStore,
        error: ClaimedHttpError,
    ) -> impl Future<Output = Self::Error> + Send;

    /// Map a bare private-store failure.
    fn map_store_error(&mut self, error: PrivateStoreError) -> Self::Error;
    fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        None
    }

    /// Content-free sub-reason and response numbers for a failed refresh.
    ///
    /// Called once before the failure is observed; the error is never logged.
    fn failure_detail(&mut self, error: &Self::Error) -> CredentialRefreshDetail {
        let _ = error;
        CredentialRefreshDetail::default()
    }

    /// Dialect hook after a post-start failure that leaves durable Unknown.
    ///
    /// Default is a no-op. xAI restores retryable failures to Ready so the
    /// stored refresh token can be exchanged on the next claim.
    fn after_post_start_failure(
        &mut self,
        store: &PrivateCredentialStore,
        error: &Self::Error,
    ) -> impl Future<Output = ()> + Send {
        let _ = (store, error);
        std::future::ready(())
    }
}

pub trait ClaimedRefreshHooks: ExchangeDialect<Validated = CredentialRecord> {
    fn fence_needing_refresh(
        &mut self,
    ) -> impl Future<Output = Result<Option<CredentialFence>, Self::Error>> + Send;
    fn reclaim_unknown_refresh(&self) -> bool {
        false
    }
}

pub trait ClaimedRevokeHooks: ExchangeDialect<Prepared = (), Validated = ()> {
    type Output;
    fn fence_to_revoke(
        &mut self,
    ) -> impl Future<Output = Result<CredentialFence, Self::Error>> + Send;
    fn output_from_revoked(
        &mut self,
        generation: CredentialGeneration,
    ) -> Result<Self::Output, Self::Error>;
}
