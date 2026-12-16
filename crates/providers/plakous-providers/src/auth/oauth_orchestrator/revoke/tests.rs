use super::super::test_support::{RecordingObserver, fixture_store, spawn_loopback_response};
use super::*;
use crate::test_http::{TestResult, test_endpoint};
use std::future::Future;
use std::time::{Duration, Instant};

use crate::transport::{Client as HttpClient, ExchangeControl, Limits, Method, Origin, Request};

use crate::auth::oauth_orchestrator::CLAIM_WAIT;
use crate::auth::oauth_orchestrator::hooks::{
    BuildRequestFailure, ClaimedRevokeHooks, CredentialRefreshFailureClass,
    CredentialRefreshObserver, CredentialRefreshPhase,
};
use crate::auth::{
    ClaimedHttpError, ClaimedHttpResponse, CredentialFence, CredentialGeneration, CredentialRecord,
    CredentialSlotId, CredentialStatus, PrivateCredentialStore, PrivateStoreError, RefreshClaim,
    SecretBytes, SubscriptionIntegrationProfileId,
};

struct ScriptedRevokeHooks<'a> {
    observer: &'a RecordingObserver,
    fence: CredentialFence,
    peer_refreshes: Option<(&'a PrivateCredentialStore, usize)>,
    authorize: Result<(), &'static str>,
    build_failure: Option<bool>,
    origin: Option<Origin>,
    accept: Result<(), &'static str>,
}

impl crate::auth::oauth_orchestrator::ExchangeDialect for ScriptedRevokeHooks<'_> {
    type Error = &'static str;
    type Prepared = ();
    type Validated = ();

    fn check_profile(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        std::future::ready(Ok(()))
    }

    fn build(
        &mut self,
        _claim: &RefreshClaim,
    ) -> Result<((), Request), BuildRequestFailure<Self::Error>> {
        if let Some(restore) = self.build_failure {
            return Err(if restore {
                BuildRequestFailure::Restore("encode")
            } else {
                BuildRequestFailure::LeaveQuarantined("corrupt")
            });
        }
        let origin = self
            .origin
            .clone()
            .unwrap_or_else(|| Origin::parse("https://127.0.0.1:1").expect("origin"));
        Ok((
            (),
            Request::new(
                origin,
                Method::POST,
                "/revoke",
                crate::transport::HeaderMap::new(),
                crate::transport::Bytes::new(),
                &Limits::default(),
            )
            .expect("request"),
        ))
    }

    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        std::future::ready(self.authorize)
    }

    fn exchange_control(&mut self) -> ExchangeControl {
        ExchangeControl::new(Instant::now() + Duration::from_secs(5))
    }

    fn validate(
        &mut self,
        (): (),
        _response: &mut ClaimedHttpResponse,
    ) -> impl Future<Output = Result<(), Self::Error>> {
        std::future::ready(self.accept)
    }

    fn map_claimed_http_error(
        &mut self,
        _store: &PrivateCredentialStore,
        _error: ClaimedHttpError,
    ) -> impl Future<Output = Self::Error> {
        std::future::ready("transport")
    }

    fn map_store_error(&mut self, error: PrivateStoreError) -> Self::Error {
        if error == PrivateStoreError::StoreBusy {
            "busy"
        } else {
            "store"
        }
    }

    fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        Some(self.observer)
    }
}

#[tokio::test(start_paused = true)]
async fn revoke_with_a_ready_lease_refuses_without_a_claim() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let _lease = store.acquire_ready(&fence)?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedRevokeHooks {
        observer: &observer,
        fence: fence.clone(),
        peer_refreshes: None,
        authorize: Ok(()),
        build_failure: None,
        origin: None,
        accept: Ok(()),
    };
    let client = HttpClient::new_http1(Limits::default())?;
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        CLAIM_WAIT + Duration::from_secs(1),
        run_claimed_revoke(&store, &client, &mut hooks),
    )
    .await?;
    assert_eq!(outcome, Err("busy"));
    assert!(started.elapsed() >= CLAIM_WAIT);
    assert_eq!(store.load()?, Some(fence));
    assert_eq!(observer.phases(), [] as [CredentialRefreshPhase; 0]);
    Ok(())
}

#[tokio::test]
async fn revoke_claims_the_reread_generation_after_a_peer_refresh() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_response(
        endpoint.listener,
        endpoint.acceptor,
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
    );
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedRevokeHooks {
        observer: &observer,
        fence,
        peer_refreshes: Some((&store, 1)),
        authorize: Ok(()),
        build_failure: None,
        origin: Some(Origin::parse(&endpoint.origin)?),
        accept: Ok(()),
    };
    assert_eq!(
        run_claimed_revoke(&store, &endpoint.client, &mut hooks).await,
        Ok(())
    );
    server.await??;
    let revoked = store.load()?.ok_or("missing tombstone")?;
    assert_eq!(revoked.status(), CredentialStatus::Revoked);
    assert_eq!(
        revoked.generation(),
        hooks.fence.generation().next()?.next()?
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_second_peer_refresh_leaves_revoke_busy_without_claiming() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedRevokeHooks {
        observer: &observer,
        fence: fence.clone(),
        peer_refreshes: Some((&store, 2)),
        authorize: Ok(()),
        build_failure: None,
        origin: None,
        accept: Ok(()),
    };
    let client = HttpClient::new_http1(Limits::default())?;
    assert_eq!(
        run_claimed_revoke(&store, &client, &mut hooks).await,
        Err("busy")
    );
    assert_eq!(hooks.fence.generation().get(), fence.generation().get() + 4);
    assert_eq!(store.load()?, Some(hooks.fence));
    assert_eq!(observer.phases(), [] as [CredentialRefreshPhase; 0]);
    Ok(())
}

#[tokio::test]
async fn authorize_dispatch_failure_emits_restored() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedRevokeHooks {
        observer: &observer,
        fence,
        peer_refreshes: None,
        authorize: Err("denied"),
        build_failure: None,
        origin: None,
        accept: Ok(()),
    };
    let error = run_claimed_revoke(
        &store,
        &HttpClient::new_http1(Limits::default())?,
        &mut hooks,
    )
    .await
    .err()
    .ok_or("expected failure")?;
    assert_eq!(error, "denied");
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Restored
        ]
    );
    let events = observer.events.lock().unwrap();
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::NotReady)
    );
    Ok(())
}

#[tokio::test]
async fn revoke_build_failure_reopens_with_the_observed_durable_disposition() -> TestResult {
    for restore in [true, false] {
        let (directory, store, fence) = fixture_store()?;
        let observer = RecordingObserver::default();
        let mut hooks = ScriptedRevokeHooks {
            observer: &observer,
            peer_refreshes: None,
            fence: fence.clone(),
            authorize: Ok(()),
            build_failure: Some(restore),
            origin: None,
            accept: Ok(()),
        };
        let result = run_claimed_revoke(
            &store,
            &HttpClient::new_http1(Limits::default())?,
            &mut hooks,
        )
        .await;
        assert_eq!(result, Err(if restore { "encode" } else { "corrupt" }));
        drop(store);
        let reopened = PrivateCredentialStore::open_slot(
            directory.path().join("credential.json"),
            SubscriptionIntegrationProfileId::new("profile")?,
            CredentialSlotId::new("primary")?,
        )?;
        let current = reopened.load()?.ok_or("missing credential")?;
        if restore {
            assert_eq!(current.status(), fence.status());
            assert_eq!(current.generation().get(), fence.generation().get() + 2);
        } else {
            assert_eq!(current.status(), CredentialStatus::RefreshOutcomeUnknown);
            assert_eq!(current.generation().get(), fence.generation().get() + 1);
        }
        assert_eq!(
            observer.phases(),
            [
                CredentialRefreshPhase::Began,
                if restore {
                    CredentialRefreshPhase::Restored
                } else {
                    CredentialRefreshPhase::Quarantined
                }
            ]
        );
    }
    Ok(())
}

#[tokio::test]
async fn revoke_accept_failure_reopens_quarantined() -> TestResult {
    let (directory, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_response(
        endpoint.listener,
        endpoint.acceptor,
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
    );
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedRevokeHooks {
        observer: &observer,
        fence: fence.clone(),
        peer_refreshes: None,
        authorize: Ok(()),
        build_failure: None,
        origin: Some(Origin::parse(&endpoint.origin)?),
        accept: Err("rejected"),
    };
    let error = run_claimed_revoke(&store, &endpoint.client, &mut hooks)
        .await
        .err()
        .ok_or("accept failure was committed")?;
    assert_eq!(error, "rejected");
    server.await??;
    drop(store);
    let reopened = PrivateCredentialStore::open_slot(
        directory.path().join("credential.json"),
        SubscriptionIntegrationProfileId::new("profile")?,
        CredentialSlotId::new("primary")?,
    )?;
    let current = reopened.load()?.ok_or("missing credential")?;
    assert_eq!(current.status(), CredentialStatus::RefreshOutcomeUnknown);
    assert_eq!(current.generation().get(), fence.generation().get() + 1);
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Quarantined
        ]
    );
    let events = observer.events.lock().unwrap();
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::Validation)
    );
    Ok(())
}
impl ClaimedRevokeHooks for ScriptedRevokeHooks<'_> {
    type Output = ();
    fn fence_to_revoke(&mut self) -> impl Future<Output = Result<CredentialFence, Self::Error>> {
        let fence = self.fence.clone();
        if let Some((store, remaining)) = &mut self.peer_refreshes
            && *remaining > 0
        {
            let claim = store.begin_refresh(&fence).expect("peer claim");
            let replacement = CredentialRecord::new(
                fence.profile_id().clone(),
                fence.account_binding().clone(),
                claim.fence().generation().next().expect("next generation"),
                CredentialStatus::Ready,
                SecretBytes::new(b"refreshed payload".to_vec()),
            )
            .expect("refreshed credential");
            self.fence = store
                .complete_refresh(claim.start(), replacement)
                .expect("peer refresh completion");
            *remaining -= 1;
        }
        std::future::ready(Ok(fence))
    }
    fn output_from_revoked(
        &mut self,
        _generation: CredentialGeneration,
    ) -> Result<Self::Output, Self::Error> {
        Ok(())
    }
}
