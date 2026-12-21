//! The claimed HTTP exchange and its consuming terminal operations.

use super::{PrivateCredentialStore, PrivateStoreError, RefreshClaim, StartedRefreshClaim};
use crate::auth::{CredentialFence, CredentialGeneration, CredentialRecord};
use crate::transport::{
    Bytes as HttpBytes, Client as HttpClient, ExchangeControl, Failure as HttpFailure,
    Headers as HttpHeaders, Request as HttpRequest, ResponseBody, StatusCode, TransmissionFact,
};
use std::fmt;
use std::sync::Arc;

tokio::task_local! {
    static LOGIN_GUARD: Arc<dyn Send + Sync>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimedHttpDisposition {
    RestoredNotStarted,
    QuarantinedMayHaveTransmitted,
    StoreFailure,
}

#[derive(Debug)]
pub struct ClaimedHttpError {
    disposition: ClaimedHttpDisposition,
    transport: Option<HttpFailure>,
}

impl ClaimedHttpError {
    #[must_use]
    pub const fn disposition(&self) -> ClaimedHttpDisposition {
        self.disposition
    }

    #[must_use]
    pub const fn transport_failure(&self) -> Option<HttpFailure> {
        self.transport
    }
}

pub struct ClaimedHttpResponse {
    status: StatusCode,
    headers: HttpHeaders,
    body: ResponseBody,
    claim: StartedRefreshClaim,
    clean_eof: bool,
    body_failed: bool,
    transport_failure: Option<HttpFailure>,
}

struct AbortQueued(tokio::task::AbortHandle);

impl Drop for AbortQueued {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Restores an unstarted refresh claim if the caller's future is dropped while
/// the blocking-pool claim write is returning, so a never-sent credential does
/// not stay durably quarantined as Unknown.
struct UnstartedHandoff {
    store: PrivateCredentialStore,
    runtime: tokio::runtime::Handle,
    claim: Option<RefreshClaim>,
}

impl UnstartedHandoff {
    fn into_claim(mut self) -> RefreshClaim {
        self.claim
            .take()
            .unwrap_or_else(|| unreachable!("unstarted claim already taken"))
    }
}

impl Drop for UnstartedHandoff {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            let store = self.store.clone();
            drop(self.runtime.spawn_blocking(move || {
                let _ = store.restore_refresh_definitely_not_started(claim);
            }));
        }
    }
}

impl ClaimedHttpResponse {
    /// Returns the wire status without interpreting it.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns bounded, redaction-marked response headers.
    #[must_use]
    pub const fn headers(&self) -> &HttpHeaders {
        &self.headers
    }

    /// Returns the credential-free Unknown fence paired with this response.
    #[must_use]
    pub fn refresh_fence(&self) -> CredentialFence {
        self.claim.fence()
    }

    /// Replaces the claimed Unknown record's payload while this response keeps
    /// the claim fenced on the slot.
    ///
    /// # Errors
    /// Returns any private-store verification or persistence error.
    pub async fn seal_unknown_payload(
        &mut self,
        store: &PrivateCredentialStore,
        payload: crate::auth::SecretBytes,
    ) -> Result<(), PrivateStoreError> {
        store.check_claim(&self.claim.0)?;
        let fence = self.claim.fence();
        store
            .on_disk(move |store| store.seal_active_claim_unknown(&fence, payload))
            .await
    }

    /// Returns whether the caller has pulled the response body through clean EOF.
    #[must_use]
    pub const fn body_completed_cleanly(&self) -> bool {
        self.clean_eof
    }

    /// Returns the content-free cause of the last failed body pull, for telemetry.
    #[must_use]
    pub const fn transport_failure(&self) -> Option<HttpFailure> {
        self.transport_failure
    }

    pub async fn next_chunk(&mut self) -> Option<Result<HttpBytes, HttpFailure>> {
        if self.clean_eof || self.body_failed {
            return None;
        }
        self.body_failed = true;
        match self.body.next_chunk().await {
            None => {
                self.clean_eof = true;
                self.body_failed = false;
                None
            }
            Some(Err(error)) => {
                self.transport_failure = Some(error);
                Some(Err(error))
            }
            Some(Ok(chunk)) => {
                self.body_failed = false;
                Some(Ok(chunk))
            }
        }
    }
}

impl fmt::Debug for ClaimedHttpResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ClaimedHttpResponse(<redacted response and refresh claim>)")
    }
}
impl PrivateCredentialStore {
    /// Keep the login's compatibility lock and recovery marker alive in any
    /// blocking store work that outlives the caller's completion future.
    #[doc(hidden)]
    pub async fn with_login_guard<F: Future>(guard: Arc<dyn Send + Sync>, login: F) -> F::Output {
        LOGIN_GUARD.scope(guard, login).await
    }

    #[doc(hidden)]
    pub async fn on_disk<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, PrivateStoreError> + Send + 'static,
    ) -> Result<T, PrivateStoreError> {
        let store = self.clone();
        let guard = LOGIN_GUARD.try_with(Arc::clone).ok();
        let task = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            operation(&store)
        });
        let _abort_queued = AbortQueued(task.abort_handle());
        task.await.map_err(|_| PrivateStoreError::Io)?
    }

    pub(in crate::auth) async fn try_begin_claim(
        &self,
        expected: &CredentialFence,
        reclaim: bool,
    ) -> Result<RefreshClaim, PrivateStoreError> {
        let expected = expected.clone();
        let runtime = tokio::runtime::Handle::current();
        self.on_disk(move |store| {
            let claim = store.claim(&expected, reclaim)?;
            Ok(UnstartedHandoff {
                store: store.clone(),
                runtime,
                claim: Some(claim),
            })
        })
        .await
        .map(UnstartedHandoff::into_claim)
    }

    pub async fn execute_claimed_http(
        &self,
        claim: RefreshClaim,
        client: &HttpClient,
        request: HttpRequest,
        control: ExchangeControl,
    ) -> Result<ClaimedHttpResponse, ClaimedHttpError> {
        use ClaimedHttpDisposition::{
            QuarantinedMayHaveTransmitted, RestoredNotStarted, StoreFailure,
        };
        self.check_claim(&claim).map_err(|_| ClaimedHttpError {
            disposition: StoreFailure,
            transport: None,
        })?;
        match client.execute(request, control).await {
            Ok(response) => Ok(ClaimedHttpResponse {
                status: response.status(),
                headers: response.headers().clone(),
                body: response.into_body(),
                claim: claim.start(),
                clean_eof: false,
                body_failed: false,
                transport_failure: None,
            }),
            Err(failure) => {
                let disposition = match failure.transmission() {
                    TransmissionFact::MayHaveTransmitted => QuarantinedMayHaveTransmitted,
                    TransmissionFact::NotStarted | TransmissionFact::RequestIncomplete => {
                        match self
                            .on_disk(move |store| {
                                store.restore_refresh_definitely_not_started(claim)
                            })
                            .await
                        {
                            Ok(_) => RestoredNotStarted,
                            Err(_) => StoreFailure,
                        }
                    }
                };
                Err(ClaimedHttpError {
                    disposition,
                    transport: Some(failure),
                })
            }
        }
    }

    pub(in crate::auth) fn complete_claimed_http(
        &self,
        response: ClaimedHttpResponse,
        replacement: CredentialRecord,
    ) -> Result<CredentialFence, PrivateStoreError> {
        if !response.clean_eof {
            return Err(PrivateStoreError::HttpResponseBodyNotComplete);
        }
        self.complete_refresh(response.claim, replacement)
    }

    pub(in crate::auth) fn logout_claimed_http(
        &self,
        response: ClaimedHttpResponse,
    ) -> Result<CredentialGeneration, PrivateStoreError> {
        self.finish(response.claim.0, |current| self.retire(&current))
    }
}
