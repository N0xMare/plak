//! One exchange for rotating a token or revoking it. Only the caller chooses
//! the terminal write, so a revoke can never publish a Ready credential.

use std::time::Instant;

use super::{
    BuildRequestFailure, CredentialRefreshFailureClass as Class, CredentialRefreshPhase as Phase,
    ExchangeDialect, RefreshAttempt, emit_refresh, emit_refresh_detailed, http_status_class,
    transport_failure_class,
};
use crate::auth::{
    ClaimedHttpDisposition, ClaimedHttpResponse, PrivateCredentialStore, PrivateStoreError,
    RefreshClaim,
};
use crate::transport::{Client, Failure};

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

    let built = match hooks.build(&claim) {
        Ok(request) => hooks
            .authorize_dispatch()
            .await
            .map(|()| request)
            .map_err(|e| (BuildRequestFailure::Restore(e), Class::NotReady)),
        Err(error) => Err((error, Class::Validation)),
    };
    let (prepared, request) = match built {
        Ok(request) => request,
        Err((failure, class)) => {
            let (error, phase, class) = match failure {
                BuildRequestFailure::LeaveQuarantined(e) => (e, Phase::Quarantined, class),
                BuildRequestFailure::Restore(e) => match store
                    .on_disk(move |s| s.restore_refresh_definitely_not_started(claim))
                    .await
                {
                    Ok(_) => (e, Phase::Restored, class),
                    Err(error) => (
                        hooks.map_store_error(error),
                        Phase::OutcomeUnknown,
                        Class::Store,
                    ),
                },
            };
            let detail = hooks.failure_detail(&error);
            emit_refresh_detailed(
                hooks.observer(),
                &attempt,
                phase,
                Some(class),
                None,
                None,
                detail,
            );
            return Err(error);
        }
    };

    let control = hooks.exchange_control();
    let mut response = match hooks
        .execute_claimed(store, client, claim, request, control)
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let phase = if error.disposition() == ClaimedHttpDisposition::RestoredNotStarted {
                Phase::Restored
            } else {
                Phase::OutcomeUnknown
            };
            let cause = error.transport_failure();
            emit_refresh(
                hooks.observer(),
                &attempt,
                phase,
                transport_failure_class(cause).or(Some(Class::Store)),
                None,
                cause.map(Failure::phase),
            );
            let error = hooks.map_claimed_http_error(store, error).await;
            hooks.after_post_start_failure(store, &error).await;
            return Err(error);
        }
    };
    let status = response.status();
    let http = Some(status.as_u16());
    let validated = match hooks.validate(prepared, &mut response).await {
        Ok(value) => hooks
            .recheck_profile_before_complete()
            .await
            .map(|()| value),
        Err(error) => Err(error),
    };
    let value = match validated {
        Ok(value) => value,
        Err(error) => {
            let cause = response.transport_failure();
            drop(response);
            let class = transport_failure_class(cause).unwrap_or_else(|| {
                if status.is_success() {
                    Class::Validation
                } else {
                    http_status_class(status)
                }
            });
            let detail = hooks.failure_detail(&error);
            emit_refresh_detailed(
                hooks.observer(),
                &attempt,
                Phase::Quarantined,
                Some(class),
                http,
                cause.map(Failure::phase),
                detail,
            );
            hooks.after_post_start_failure(store, &error).await;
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
            let error = hooks.map_store_error(error);
            hooks.after_post_start_failure(store, &error).await;
            Err(error)
        }
    }
}
