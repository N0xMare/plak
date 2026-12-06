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

/// Dialect hooks for the shared claimed-refresh ladder.
///
/// The orchestrator owns claim lifecycle, execute, quarantine, and complete.
/// Dialects own wire shape, token crypto, and typed errors.
pub trait ClaimedRefreshHooks {
    /// Dialect error type (redaction-safe).
    type Error;
    /// State carried from claim payload through response validation.
    type Prepared: Send;
    /// Success value returned to the manager (usually `()`).
    type Output;

    /// Profile / kill-switch / acceptance admission (entry of the ladder).
    ///
    /// # Errors
    ///
    /// Returns a dialect error when the compatibility profile is inactive.
    fn check_profile(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Load the fence that needs refresh, or `Ok(None)` when access is still fresh.
    ///
    /// Dialects hold flight locks and optional request-gate permits here.
    ///
    /// # Errors
    ///
    /// Returns a dialect error for missing, changed, or unavailable credentials.
    fn fence_needing_refresh(
        &mut self,
    ) -> impl Future<Output = Result<Option<CredentialFence>, Self::Error>> + Send;

    /// Success when `fence_needing_refresh` reports no refresh is needed.
    ///
    /// # Errors
    ///
    /// Returns a dialect error only if constructing the success value fails.
    fn fresh_output(&mut self) -> Result<Self::Output, Self::Error>;

    /// Build the provider refresh request from the unstarted claim payload.
    ///
    /// # Errors
    ///
    /// Returns [`BuildRequestFailure::LeaveQuarantined`] for corrupt payloads
    /// or binding mismatches, and [`BuildRequestFailure::Restore`] for local
    /// encode / header / request construction failures before transport.
    fn build_refresh_request(
        &mut self,
        claim: &RefreshClaim,
    ) -> Result<(Self::Prepared, HttpRequest), BuildRequestFailure<Self::Error>>;

    /// Pre-start dispatch authorization (rate gate, external cancel).
    ///
    /// Failure restores the unstarted claim.
    ///
    /// # Errors
    ///
    /// Returns a dialect error when dispatch is denied or already cancelled.
    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Deadline / transport cancellation for the claimed exchange.
    fn exchange_control(&mut self) -> ExchangeControl;

    /// Execute the claimed HTTP exchange.
    ///
    /// Default calls [`PrivateCredentialStore::execute_claimed_http`]. Dialects
    /// may wrap with cancel-select while still awaiting the store future.
    ///
    /// # Errors
    ///
    /// Returns a store-owned claimed HTTP failure disposition.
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

    /// Parse the response, validate tokens, and build the next Ready record.
    ///
    /// On `Err`, the orchestrator quarantines the claimed response.
    ///
    /// # Errors
    ///
    /// Returns a dialect error for provider, validation, or crypto failures.
    fn validate_tokens(
        &mut self,
        prepared: Self::Prepared,
        response: &mut ClaimedHttpResponse,
    ) -> impl Future<Output = Result<CredentialRecord, Self::Error>> + Send;

    /// Re-check profile/acceptance immediately before complete.
    ///
    /// # Errors
    ///
    /// Returns a dialect error when the profile became inactive mid-refresh.
    fn recheck_profile_before_complete(
        &mut self,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Map a store-owned claimed HTTP failure after the orchestrator has
    /// already restored any unstarted
    /// [`crate::auth::ClaimedHttpDisposition::ClaimRejected`] claim.
    ///
    /// Dialects must not restore again; the claim is already taken or restored.
    fn map_claimed_http_error(
        &mut self,
        store: &PrivateCredentialStore,
        error: ClaimedHttpError,
    ) -> impl Future<Output = Self::Error> + Send;

    /// Map a bare private-store failure.
    fn map_store_error(&mut self, error: PrivateStoreError) -> Self::Error;

    /// Map a successful complete fence into the dialect output.
    ///
    /// # Errors
    ///
    /// Returns a dialect error if post-complete bookkeeping fails.
    fn output_from_completed(
        &mut self,
        fence: CredentialFence,
    ) -> Result<Self::Output, Self::Error>;

    /// Optional content-free observer for ladder exits. Default: none.
    fn refresh_observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        None
    }

    /// Content-free sub-reason and response numbers for a failed refresh.
    ///
    /// Called once before the failure is observed; the error is never logged.
    fn failure_detail(&mut self, error: &Self::Error) -> CredentialRefreshDetail {
        let _ = error;
        CredentialRefreshDetail::default()
    }

    /// When true, [`PrivateCredentialStore::begin_refresh_reclaiming_unknown`]
    /// is used instead of [`PrivateCredentialStore::begin_refresh`].
    fn reclaim_unknown_refresh(&self) -> bool {
        false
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

/// Dialect hooks for the shared claimed-revoke ladder.
pub trait ClaimedRevokeHooks {
    /// Dialect error type (redaction-safe).
    type Error;
    /// Success value (status or generation).
    type Output;

    /// Profile admission before revoke.
    ///
    /// # Errors
    ///
    /// Returns a dialect error when the compatibility profile is inactive.
    fn check_profile(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Fence to revoke after flight / account checks. If
    /// [`Self::can_reread_revoke_fence`] is true, this can be called once more
    /// under the same flight and must return a fresh read.
    ///
    /// # Errors
    ///
    /// Returns a dialect error for missing or changed credentials.
    fn fence_to_revoke(
        &mut self,
    ) -> impl Future<Output = Result<CredentialFence, Self::Error>> + Send;

    /// Whether a new fence can be read without invalidating revoke
    /// preflight. Hooks bound to a captured fence return false; a move then
    /// reports contention so the caller can rerun preflight.
    fn can_reread_revoke_fence(&self) -> bool {
        true
    }

    /// Build the provider revoke request from the unstarted claim payload.
    ///
    /// # Errors
    ///
    /// Same disposition rules as
    /// [`ClaimedRefreshHooks::build_refresh_request`].
    fn build_revoke_request(
        &mut self,
        claim: &RefreshClaim,
    ) -> Result<HttpRequest, BuildRequestFailure<Self::Error>>;

    /// Pre-start dispatch authorization.
    ///
    /// # Errors
    ///
    /// Returns a dialect error when dispatch is denied.
    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Deadline / transport cancellation for the claimed exchange.
    fn exchange_control(&mut self) -> ExchangeControl;

    /// Execute the claimed HTTP exchange (default: store bridge).
    ///
    /// # Errors
    ///
    /// Returns a store-owned claimed HTTP failure disposition.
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

    /// Accept provider revoke response (status / body). Failure → quarantine.
    ///
    /// # Errors
    ///
    /// Returns a dialect error for non-success status or invalid body.
    fn accept_revoke_response(
        &mut self,
        response: &mut ClaimedHttpResponse,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Re-check profile before tombstone commit.
    ///
    /// # Errors
    ///
    /// Returns a dialect error when the profile became inactive mid-revoke.
    fn recheck_profile_before_complete(
        &mut self,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    /// Map a store-owned claimed HTTP failure after the orchestrator has
    /// already restored any unstarted
    /// [`crate::auth::ClaimedHttpDisposition::ClaimRejected`] claim.
    fn map_claimed_http_error(
        &mut self,
        store: &PrivateCredentialStore,
        error: ClaimedHttpError,
    ) -> impl Future<Output = Self::Error> + Send;

    /// Map a bare private-store failure.
    fn map_store_error(&mut self, error: PrivateStoreError) -> Self::Error;

    /// Map the revoked generation into dialect output (clear selection, etc.).
    ///
    /// # Errors
    ///
    /// Returns a dialect error if post-revoke bookkeeping fails.
    fn output_from_revoked(
        &mut self,
        generation: CredentialGeneration,
    ) -> Result<Self::Output, Self::Error>;

    /// Optional content-free observer for ladder exits. Default: none.
    fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        None
    }
}
