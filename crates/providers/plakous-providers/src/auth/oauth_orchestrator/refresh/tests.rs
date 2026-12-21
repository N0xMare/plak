use super::super::test_support::{RecordingObserver, fixture_store, spawn_loopback_response};
use super::*;
use crate::test_http::{TestResult, test_endpoint};
use std::future::Future;
use std::time::{Duration, Instant};

use crate::transport::{Client as HttpClient, ExchangeControl, Limits, Method, Origin, Request};

use crate::auth::oauth_orchestrator::{
    BuildRequestFailure, ClaimedRefreshHooks, CredentialRefreshFailureClass,
    CredentialRefreshObserver, CredentialRefreshPhase,
};
use crate::auth::{
    AccountBinding, ClaimedHttpError, ClaimedHttpResponse, CredentialFence, CredentialGeneration,
    CredentialRecord, CredentialStatus, PrivateStoreError, RefreshClaim, SecretBytes,
    SubscriptionIntegrationProfileId,
};

struct ScriptedHooks<'a> {
    observer: &'a RecordingObserver,
    fence: Option<CredentialFence>,
    build: BuildMode,
    authorize: Result<(), &'static str>,
    validate: ValidateMode,
    request: Option<Request>,
    control: Duration,
}

enum BuildMode {
    Restore,
    LeaveQuarantined,
    Request,
}

enum ValidateMode {
    Fail,
    Complete,
    BadGeneration,
}

impl crate::auth::oauth_orchestrator::ExchangeDialect for ScriptedHooks<'_> {
    type Error = &'static str;
    type Prepared = ();
    type Validated = CredentialRecord;

    fn build(
        &mut self,
        _claim: &RefreshClaim,
    ) -> Result<(Self::Prepared, Request), BuildRequestFailure<Self::Error>> {
        match self.build {
            BuildMode::LeaveQuarantined => Err(BuildRequestFailure::LeaveQuarantined("corrupt")),
            BuildMode::Restore => Err(BuildRequestFailure::Restore("encode")),
            BuildMode::Request => Ok((
                (),
                self.request
                    .clone()
                    .unwrap_or_else(|| dummy_request().expect("request")),
            )),
        }
    }

    fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        std::future::ready(self.authorize)
    }

    fn exchange_control(&mut self) -> ExchangeControl {
        ExchangeControl::new(Instant::now() + self.control)
    }

    async fn validate(
        &mut self,
        _prepared: Self::Prepared,
        response: &mut ClaimedHttpResponse,
    ) -> Result<CredentialRecord, Self::Error> {
        match self.validate {
            ValidateMode::Fail => Err("validate"),
            ValidateMode::Complete | ValidateMode::BadGeneration => {
                crate::auth::oauth_orchestrator::pull_claimed_body(response, 1024)
                    .await
                    .map_err(|_| "validate")?;
                let generation = match self.validate {
                    ValidateMode::Complete => 3,
                    ValidateMode::BadGeneration | ValidateMode::Fail => 1,
                };
                replacement_record(generation).map_err(|_| "validate")
            }
        }
    }

    fn map_claimed_http_error(&mut self, _error: ClaimedHttpError) -> Self::Error {
        "transport"
    }

    fn map_store_error(&mut self, _error: PrivateStoreError) -> Self::Error {
        "store"
    }

    fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
        Some(self.observer)
    }
}

fn dummy_request() -> TestResult<Request> {
    let origin = Origin::parse("https://127.0.0.1:1")?;
    Ok(Request::new(
        origin,
        Method::POST,
        "/token",
        crate::transport::HeaderMap::new(),
        crate::transport::Bytes::new(),
        &Limits::default(),
    )?)
}

fn client() -> TestResult<HttpClient> {
    Ok(HttpClient::new_http1(Limits::default())?)
}

#[tokio::test(flavor = "current_thread")]
async fn a_ready_lease_does_not_block_the_refresh_executor() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let lease = store.acquire_ready(&fence)?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::LeaveQuarantined,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_secs(1),
    };
    let client = client()?;
    let mut refresh = std::pin::pin!(run_claimed_refresh(&store, &client, &mut hooks));
    let first_poll =
        std::future::poll_fn(|cx| std::task::Poll::Ready(refresh.as_mut().poll(cx))).await;
    drop(lease);
    assert!(
        first_poll.is_pending(),
        "the refresh completed before the lease was released"
    );
    assert_eq!(refresh.await, Err("corrupt"));
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Quarantined
        ]
    );
    Ok(())
}

#[tokio::test]
async fn moved_claim_fence_rechecks_whether_refresh_is_needed() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let replacement = replacement_record(2)?;
    store.replace(fence.generation(), &replacement)?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::LeaveQuarantined,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_secs(1),
    };
    run_claimed_refresh(&store, &client()?, &mut hooks).await?;
    assert_eq!(store.load()?, Some(replacement.fence()));
    assert_eq!(observer.phases(), [] as [CredentialRefreshPhase; 0]);
    Ok(())
}

#[tokio::test]
async fn no_refresh_needed_emits_nothing() -> TestResult {
    let (_dir, store, _fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: None,
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_millis(50),
    };
    run_claimed_refresh(&store, &client()?, &mut hooks).await?;
    assert_eq!(observer.phases(), [] as [CredentialRefreshPhase; 0]);
    Ok(())
}

#[tokio::test]
async fn leave_quarantined_emits_began_then_quarantined() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::LeaveQuarantined,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_millis(50),
    };
    let error = run_claimed_refresh(&store, &client()?, &mut hooks)
        .await
        .err()
        .ok_or("expected failure")?;
    assert_eq!(error, "corrupt");
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Quarantined
        ]
    );
    let events = observer.events.lock().unwrap();
    assert_eq!(events[0].generation, 2);
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::Validation)
    );
    Ok(())
}

#[tokio::test]
async fn restore_build_emits_began_then_restored() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Restore,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_millis(50),
    };
    let error = run_claimed_refresh(&store, &client()?, &mut hooks)
        .await
        .err()
        .ok_or("expected failure")?;
    assert_eq!(error, "encode");
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Restored
        ]
    );
    Ok(())
}

#[tokio::test]
async fn authorize_dispatch_failure_emits_restored() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Err("denied"),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_millis(50),
    };
    let error = run_claimed_refresh(&store, &client()?, &mut hooks)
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
async fn unstarted_transport_emits_restored() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: None,
        control: Duration::from_millis(50),
    };
    let error = run_claimed_refresh(&store, &client()?, &mut hooks)
        .await
        .err()
        .ok_or("expected failure")?;
    assert_eq!(error, "transport");
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Restored
        ]
    );
    let events = observer.events.lock().unwrap();
    assert!(events[1].transport_phase.is_some());
    assert!(matches!(
        events[1].failure_class,
        Some(
            CredentialRefreshFailureClass::Transport
                | CredentialRefreshFailureClass::Timeout
                | CredentialRefreshFailureClass::Store
        )
    ));
    Ok(())
}

#[tokio::test]
async fn completed_refresh_emits_began_then_completed() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_ok(endpoint.listener, endpoint.acceptor);
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::Complete,
        request: Some(loopback_request(Origin::parse(&endpoint.origin)?)?),
        control: Duration::from_secs(30),
    };
    run_claimed_refresh(&store, &endpoint.client, &mut hooks).await?;
    server.await??;
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Completed
        ]
    );
    Ok(())
}

#[tokio::test]
async fn credential_refresh_body_failure_keeps_transport_phase() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_response(
        endpoint.listener,
        endpoint.acceptor,
        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nx",
    );
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::Complete,
        request: Some(loopback_request(Origin::parse(&endpoint.origin)?)?),
        control: Duration::from_secs(30),
    };
    assert_eq!(
        run_claimed_refresh(&store, &endpoint.client, &mut hooks).await,
        Err("validate")
    );
    server.await??;
    let events = observer.events.lock().unwrap();
    assert_eq!(events[1].phase, CredentialRefreshPhase::Quarantined);
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::Transport)
    );
    assert_eq!(
        events[1].transport_phase,
        Some(crate::transport::Phase::ResponseBody)
    );
    Ok(())
}

#[tokio::test]
async fn validate_failure_emits_quarantined() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_ok(endpoint.listener, endpoint.acceptor);
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::Fail,
        request: Some(loopback_request(Origin::parse(&endpoint.origin)?)?),
        control: Duration::from_secs(30),
    };
    let error = run_claimed_refresh(&store, &endpoint.client, &mut hooks)
        .await
        .err()
        .ok_or("expected failure")?;
    assert_eq!(error, "validate");
    server.await??;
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

#[tokio::test]
async fn complete_store_fail_emits_outcome_unknown() -> TestResult {
    let (_dir, store, fence) = fixture_store()?;
    let endpoint = test_endpoint().await?;
    let server = spawn_loopback_ok(endpoint.listener, endpoint.acceptor);
    let observer = RecordingObserver::default();
    let mut hooks = ScriptedHooks {
        observer: &observer,
        fence: Some(fence),
        build: BuildMode::Request,
        authorize: Ok(()),
        validate: ValidateMode::BadGeneration,
        request: Some(loopback_request(Origin::parse(&endpoint.origin)?)?),
        control: Duration::from_secs(30),
    };
    let error = run_claimed_refresh(&store, &endpoint.client, &mut hooks)
        .await
        .err()
        .ok_or("expected failure")?;
    assert_eq!(error, "store");
    server.await??;
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::OutcomeUnknown
        ]
    );
    let events = observer.events.lock().unwrap();
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::Store)
    );
    Ok(())
}

fn replacement_record(generation: u64) -> TestResult<CredentialRecord> {
    Ok(CredentialRecord::new(
        SubscriptionIntegrationProfileId::new("profile")?,
        AccountBinding::new("opaque-account")?,
        CredentialGeneration::new(generation)?,
        CredentialStatus::Ready,
        SecretBytes::new(b"next".to_vec()),
    )?)
}

fn loopback_request(origin: Origin) -> TestResult<Request> {
    Ok(Request::new(
        origin,
        Method::POST,
        "/token",
        crate::transport::HeaderMap::new(),
        crate::transport::Bytes::new(),
        &Limits::default(),
    )?)
}

fn spawn_loopback_ok(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
) -> tokio::task::JoinHandle<TestResult> {
    spawn_loopback_response(
        listener,
        acceptor,
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
    )
}
impl ClaimedRefreshHooks for ScriptedHooks<'_> {
    fn fence_needing_refresh(
        &mut self,
    ) -> impl Future<Output = Result<Option<CredentialFence>, Self::Error>> {
        std::future::ready(Ok(self.fence.take()))
    }
}

#[tokio::test]
async fn quarantine_seal_precedes_authorize_dispatch_and_refusal_restores_original() -> TestResult {
    struct QuarantineOrderHooks<'a> {
        observer: &'a RecordingObserver,
        store: &'a PrivateCredentialStore,
        fence: Option<CredentialFence>,
        saw_sealed_at_authorize: bool,
    }

    impl crate::auth::oauth_orchestrator::ExchangeDialect for QuarantineOrderHooks<'_> {
        type Error = &'static str;
        type Prepared = ();
        type Validated = CredentialRecord;

        fn build(
            &mut self,
            _claim: &RefreshClaim,
        ) -> Result<(Self::Prepared, Request), BuildRequestFailure<Self::Error>> {
            Ok(((), dummy_request().expect("request")))
        }

        fn quarantine_before_dispatch(&self, (): &Self::Prepared) -> Option<SecretBytes> {
            Some(SecretBytes::new(b"scrubbed".to_vec()))
        }

        fn authorize_dispatch(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
            let payload = self
                .store
                .inspect_payload(|p| p.expose_secret().to_vec())
                .expect("inspect during authorize")
                .expect("claimed record");
            self.saw_sealed_at_authorize = payload == b"scrubbed";
            std::future::ready(Err("denied"))
        }

        fn exchange_control(&mut self) -> ExchangeControl {
            ExchangeControl::new(Instant::now() + Duration::from_millis(50))
        }

        fn validate(
            &mut self,
            (): Self::Prepared,
            _response: &mut ClaimedHttpResponse,
        ) -> impl Future<Output = Result<CredentialRecord, Self::Error>> {
            std::future::ready(Err("unexpected"))
        }

        fn map_claimed_http_error(&mut self, _error: ClaimedHttpError) -> Self::Error {
            "transport"
        }

        fn map_store_error(&mut self, _error: PrivateStoreError) -> Self::Error {
            "store"
        }

        fn observer(&self) -> Option<&dyn CredentialRefreshObserver> {
            Some(self.observer)
        }
    }

    impl ClaimedRefreshHooks for QuarantineOrderHooks<'_> {
        fn fence_needing_refresh(
            &mut self,
        ) -> impl Future<Output = Result<Option<CredentialFence>, Self::Error>> {
            std::future::ready(Ok(self.fence.take()))
        }
    }

    let (_dir, store, fence) = fixture_store()?;
    let original = store
        .inspect_payload(|p| p.expose_secret().to_vec())?
        .ok_or("missing fixture")?;
    let observer = RecordingObserver::default();
    let mut hooks = QuarantineOrderHooks {
        observer: &observer,
        store: &store,
        fence: Some(fence),
        saw_sealed_at_authorize: false,
    };
    let error = run_claimed_refresh(&store, &client()?, &mut hooks)
        .await
        .err()
        .ok_or("expected authorization denial")?;
    assert_eq!(error, "denied");
    assert!(
        hooks.saw_sealed_at_authorize,
        "authorize_dispatch ran before quarantine_before_dispatch sealed disk"
    );
    let restored = store.load()?.ok_or("missing restored record")?;
    assert_eq!(restored.status(), CredentialStatus::Ready);
    let restored_payload = store
        .inspect_payload(|p| p.expose_secret().to_vec())?
        .ok_or("missing restored payload")?;
    assert_eq!(restored_payload, original);
    assert_eq!(
        observer.phases(),
        [
            CredentialRefreshPhase::Began,
            CredentialRefreshPhase::Restored,
        ]
    );
    let events = observer.events.lock().unwrap();
    assert_eq!(
        events[1].failure_class,
        Some(CredentialRefreshFailureClass::NotReady)
    );
    Ok(())
}
