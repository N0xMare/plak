//! One exchange for rotating a token or revoking it. Only the caller chooses
//! the terminal write, so a revoke can never publish a Ready credential.

use std::time::Instant;

use super::{
    BuildRequestFailure, CredentialRefreshFailureClass as Class, CredentialRefreshPhase as Phase,
    ExchangeDialect, RefreshAttempt, emit_refresh, http_status_class, pull_claimed_body,
    transport_failure_class,
};
use crate::auth::{
    ClaimedHttpDisposition, ClaimedHttpResponse, CredentialFence, PrivateCredentialStore,
    PrivateStoreError, RefreshClaim, SecretBytes,
};
use crate::transport::{Client, ErrorKind, Failure};

pub(super) async fn run<H: ExchangeDialect, T: Send + 'static>(
    store: &PrivateCredentialStore,
    client: &Client,
    claim: RefreshClaim,
    hooks: &mut H,
    started: Instant,
    commit: fn(
        &PrivateCredentialStore,
        ClaimedHttpResponse,
        H::Validated,
    ) -> Result<T, PrivateStoreError>,
) -> Result<T, H::Error> {
    let attempt = RefreshAttempt::new(claim.fence().generation().get(), started);
    emit_refresh(hooks.observer(), &attempt, Phase::Began, None, None, None);

    let (prepared, request) = match hooks.build(&claim) {
        Ok(request) => request,
        Err(failure) => {
            let (error, phase, class) = match failure {
                BuildRequestFailure::LeaveQuarantined(e) => {
                    (e, Phase::Quarantined, Class::Validation)
                }
                BuildRequestFailure::Restore(e) => match store
                    .on_disk(move |s| s.restore_refresh_definitely_not_started(claim))
                    .await
                {
                    Ok(_) => (e, Phase::Restored, Class::Validation),
                    Err(error) => (
                        hooks.map_store_error(error),
                        Phase::OutcomeUnknown,
                        Class::Store,
                    ),
                },
            };
            emit_refresh(hooks.observer(), &attempt, phase, Some(class), None, None);
            return Err(error);
        }
    };

    let restore_payload = if let Some(scrubbed) = hooks.quarantine_before_dispatch(&prepared) {
        let original = SecretBytes::new(claim.payload().expose_secret().to_vec());
        let fence = claim.fence();
        if let Err(error) = store
            .on_disk(move |store| store.seal_active_claim_unknown(&fence, scrubbed))
            .await
        {
            let phase = match store
                .on_disk(move |store| store.restore_refresh_definitely_not_started(claim))
                .await
            {
                Ok(_) => Phase::Restored,
                Err(_) => Phase::OutcomeUnknown,
            };
            emit_refresh(
                hooks.observer(),
                &attempt,
                phase,
                Some(Class::Store),
                None,
                None,
            );
            return Err(hooks.map_store_error(error));
        }
        Some(original)
    } else {
        None
    };

    if let Err(e) = hooks.authorize_dispatch().await {
        let (error, phase, class) = match store
            .on_disk(move |s| s.restore_refresh_definitely_not_started(claim))
            .await
        {
            Ok(_) => (e, Phase::Restored, Class::NotReady),
            Err(error) => (
                hooks.map_store_error(error),
                Phase::OutcomeUnknown,
                Class::Store,
            ),
        };
        emit_refresh(hooks.observer(), &attempt, phase, Some(class), None, None);
        return Err(error);
    }

    let control = hooks.exchange_control();
    let claimed = claim.fence();
    let mut response = match store
        .execute_claimed_http(claim, client, request, control)
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let disposition = error.disposition();
            let cause = error.transport_failure();
            let error = hooks.map_claimed_http_error(error);
            let retryable = disposition == ClaimedHttpDisposition::QuarantinedMayHaveTransmitted
                && cause.is_some_and(|failure| failure.kind() != ErrorKind::Cancelled);
            let restorable = retryable && hooks.restores_ready(&error);
            let phase = if disposition == ClaimedHttpDisposition::RestoredNotStarted
                || (restorable && restore_ready(store, claimed, restore_payload).await)
            {
                Phase::Restored
            } else {
                Phase::OutcomeUnknown
            };
            emit_refresh(
                hooks.observer(),
                &attempt,
                phase,
                transport_failure_class(cause).or(Some(Class::Store)),
                None,
                cause.map(Failure::phase),
            );
            return Err(error);
        }
    };
    let status = response.status();
    let http = Some(status.as_u16());
    let value = match hooks.validate(prepared, &mut response).await {
        Ok(value) => value,
        Err(error) => {
            // The dialect vetoes restoration if a 2xx already rotated the
            // grant before a secondary identity check failed.
            let retryable = status.is_success()
                || (matches!(status.as_u16(), 408 | 429 | 500..=599)
                    && pull_claimed_body(&mut response, MAX_STATUS_BODY)
                        .await
                        .is_ok());
            let cause = response.transport_failure();
            let retryable =
                retryable || cause.is_some_and(|failure| failure.kind() != ErrorKind::Cancelled);
            drop(response);
            let restorable = retryable && hooks.restores_ready(&error);
            let phase = if restorable && restore_ready(store, claimed, restore_payload).await {
                Phase::Restored
            } else {
                Phase::Quarantined
            };
            let class = transport_failure_class(cause).unwrap_or_else(|| {
                if status.is_success() {
                    Class::Validation
                } else {
                    http_status_class(status)
                }
            });
            emit_refresh(
                hooks.observer(),
                &attempt,
                phase,
                Some(class),
                http,
                cause.map(Failure::phase),
            );
            return Err(error);
        }
    };
    match store.on_disk(move |s| commit(s, response, value)).await {
        Ok(receipt) => {
            emit_refresh(
                hooks.observer(),
                &attempt,
                Phase::Completed,
                None,
                http,
                None,
            );
            Ok(receipt)
        }
        Err(error) => {
            emit_refresh(
                hooks.observer(),
                &attempt,
                Phase::OutcomeUnknown,
                Some(Class::Store),
                http,
                None,
            );
            Err(hooks.map_store_error(error))
        }
    }
}

/// The most of a retryable status body read to prove it arrived whole.
const MAX_STATUS_BODY: usize = 64 * 1024;

/// Restores Ready, at the generation after the claimed one, only while the
/// stored record is still exactly the claimed one.
async fn restore_ready(
    store: &PrivateCredentialStore,
    claimed: CredentialFence,
    payload: Option<SecretBytes>,
) -> bool {
    store
        .on_disk(move |store| store.restore_unknown_to_ready(&claimed, payload))
        .await
        .is_ok()
}
