//! Session continuity under gateway custody (spec 01 §7.1): a login bound
//! under direct custody reopens through an in-process gateway over the same
//! store with an equal binding, and its exchanges (and a key-holding route's)
//! reach the upstream byte for byte as they do directly.

use std::sync::Arc;
use std::time::Duration;

use plakous_model::{
    Actor, AttemptId, BranchId, CancellationToken, ContentBlock, ConversationItem,
    ConversationView, EntryId, GenerationLimits, ModelCacheAffinity, ModelCallContext,
    ModelOperationRoot, ModelPreparationContext, ModelRequest, Provenance, RequestMetadata, RunId,
    SessionId, SessionLineage, TextBlock, TurnId,
};
use plakous_providers::auth::custody;
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

use crate::gateway::GatewayCustody;
use crate::gateway::pins::openai::{CODEX_CREDENTIAL_HEADERS, CODEX_UPSTREAM_PINS};
use crate::gateway::server::{InProcessGateway, LocalCustody, new_instance};
#[cfg(any(
    feature = "claude",
    feature = "anthropic",
    feature = "xai",
    feature = "openrouter"
))]
use crate::gateway::test_upstream::Respond;
use crate::gateway::test_upstream::{Upstream, upstream_with};
use crate::subscriptions::custody::SubscriptionCustodian;
use crate::subscriptions::state::tests::child_catalog::{MODEL, seed, selection};
use crate::subscriptions::{
    GatewaySubscriptionError, NativeProvider, NativeSubscriptionError, NativeSubscriptions,
    ResolvedProvider, SubscriptionPaths, SubscriptionRequestLimits,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CHATGPT: &str = "https://chatgpt.com/";

async fn upstream() -> TestResult<Upstream> {
    upstream_with(Arc::new(|request: &[u8]| {
        let (status, body) = fixture_reply(request);
        (status, "application/json", body)
    }))
    .await
}

fn fixture_reply(request: &[u8]) -> (&'static str, Vec<u8>) {
    if request.starts_with(b"GET /backend-api/codex/models?") {
        ("200 OK", catalog_body())
    } else if request.starts_with(b"GET /backend-api/wham/usage ") {
        ("200 OK", usage_body())
    } else if request.starts_with(b"GET /v1/models ") {
        ("200 OK", grok_catalog_body())
    } else if request.starts_with(b"GET /v1/billing?format=credits ") {
        ("200 OK", grok_usage_body())
    } else {
        (
            "400 Bad Request",
            br#"{"error":{"message":"fixture refusal","type":"invalid_request_error"}}"#.to_vec(),
        )
    }
}

fn catalog_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"models": [{
        "slug": MODEL, "visibility": "list", "priority": 1,
        "minimal_client_version": plakous_providers::routes::codex_oauth::OPENAI_CODEX_REFERENCE_CLIENT_VERSION,
        "supported_in_api": true, "tool_mode": "direct",
        "supported_reasoning_levels": [{"effort": "low"}],
        "shell_type": "shell_command", "input_modalities": ["text"],
        "context_window": 272_000, "max_context_window": 1_000_000,
        "effective_context_window_percent": 95, "auto_compact_token_limit": 240_000
    }]}))
    .unwrap_or_default()
}

fn usage_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"rate_limit":{"primary_window":{
        "used_percent":12,"limit_window_seconds":18_000,"reset_at":4_000_000_000_u64
    }}}))
    .unwrap_or_default()
}

fn grok_catalog_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"object": "list", "data": [{
        "id": GROK_MODEL, "object": "model", "created": 1, "owned_by": "xai",
        "contextWindow": 256_000
    }, {
        "id": "grok-4.7", "object": "model", "created": 1, "owned_by": "xai",
        "contextWindow": 256_000
    }]}))
    .unwrap_or_default()
}

fn grok_usage_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"config": {
        "creditUsagePercent": 12.25,
        "currentPeriod": {
            "type": "USAGE_PERIOD_TYPE_WEEKLY",
            "start": "2020-01-01T00:00:00Z",
            "end": "2099-01-01T00:00:00Z"
        }
    }}))
    .unwrap_or_default()
}

/// The SuperGrok model the fixture catalog admits.
const GROK_MODEL: &str = "grok-4.5";

fn limits() -> TestResult<SubscriptionRequestLimits> {
    Ok(SubscriptionRequestLimits::new(
        8,
        3,
        4,
        1_000_000,
        Some(Duration::from_secs(300)),
        0,
    )?)
}

fn request_gate()
-> TestResult<Arc<plakous_model::subscription_limit::TurnScopedSubscriptionRequestGate>> {
    use plakous_model::subscription_limit::{
        SystemSubscriptionGateClock, TurnScopedSubscriptionRequestGate,
    };
    Ok(Arc::new(TurnScopedSubscriptionRequestGate::new(
        limits()?,
        Arc::new(SystemSubscriptionGateClock::default()),
    )))
}

/// The non-secret session binding a host freezes for a resolved provider.
fn binding(provider: &ResolvedProvider) -> TestResult<impl PartialEq + std::fmt::Debug> {
    let authority = provider.initial_authority();
    Ok((
        provider.configuration().selected_identity(),
        provider.configuration().effective_identity(),
        authority.account_binding(),
        authority.credential_authority_binding(),
        authority.credential_generation(),
        provider.credential_selection_binding()?,
        provider.adapter_revision().to_owned(),
    ))
}

fn fixture_request(
    configured: &plakous_model::ConfiguredLanguageModel,
    observed: plakous_model::Timestamp,
    attempt: AttemptId,
    limit: Option<std::num::NonZeroU32>,
) -> TestResult<plakous_model::ModelRequestBuilder> {
    Ok(ModelRequest::builder(
        configured.configuration().selected_identity(),
        configured.configuration().effective_identity(),
        ConversationView::from_items(vec![ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(6))?,
            Actor::User,
            vec![ContentBlock::Text(TextBlock::new("fixture prompt", None)?)],
            Provenance::UserInput,
        )?])?,
        RequestMetadata::for_turn(
            RunId::try_from(Uuid::from_u128(1))?,
            TurnId::try_from(Uuid::from_u128(2))?,
            attempt,
            observed,
        ),
    )
    .limits(GenerationLimits::new(limit, Vec::new())?)
    .resolved_harness_plan_identity(plakous_model::Digest::sha256(
        plakous_model::DigestDomain::ResolvedHarnessPlan,
        1,
        &[b"fixture-harness-plan"],
    )?))
}

#[cfg(any(feature = "anthropic", feature = "xai"))]
fn key_binding(
    configured: &plakous_model::ConfiguredLanguageModel,
) -> impl PartialEq + std::fmt::Debug {
    let authority = configured.initial_authority();
    (
        configured.configuration().selected_identity(),
        configured.configuration().effective_identity(),
        authority.account_binding(),
        authority.credential_authority_binding(),
        authority.credential_generation(),
    )
}

#[cfg(any(feature = "anthropic", feature = "xai", feature = "openrouter"))]
async fn key_call(
    configured: &plakous_model::ConfiguredLanguageModel,
    now: plakous_model::Timestamp,
    limit: u32,
    policy: impl FnOnce(plakous_model::ModelRequestBuilder) -> plakous_model::ModelRequestBuilder,
) -> TestResult<(plakous_model::PreparedModelCall, ModelCallContext)> {
    let attempt = AttemptId::try_from(Uuid::from_u128(3))?;
    let builder = fixture_request(configured, now, attempt, std::num::NonZeroU32::new(limit))?;
    let plan = configured
        .registered()
        .descriptor()
        .validate_request(policy(builder).build()?)?;
    let model = configured.model();
    let authority = model.clone().revalidate_runtime_authority(now).await?;
    let call = model.prepare_call(plan, ModelPreparationContext::new(authority, now))?;
    Ok((
        call,
        ModelCallContext::new(attempt, CancellationToken::new(), None),
    ))
}

/// One model round through `provider`'s own model, which the fixture
/// refuses after recording its request.
async fn dispatch_once(provider: &ResolvedProvider) -> TestResult {
    let model = provider.model();
    let authority = provider.initial_authority().clone();
    let observed = authority.observed_at();
    let turn = TurnId::try_from(Uuid::from_u128(2))?;
    let attempt = AttemptId::try_from(Uuid::from_u128(3))?;
    let request =
        fixture_request(&provider.configured_model(), observed, attempt, None)?.build()?;
    let plan = provider
        .model
        .descriptor()
        .validate_request(request)
        .map_err(|error| format!("validate: {error}"))?;
    let _root = Arc::clone(&model).begin_operation_root(ModelOperationRoot::Turn(turn))?;
    let call = Arc::clone(&model)
        .prepare_call(
            plan,
            ModelPreparationContext::new(authority, observed).with_cache_affinity(
                ModelCacheAffinity::from_runtime_entropy(
                    SessionId::try_from(Uuid::from_u128(4))?,
                    BranchId::try_from(Uuid::from_u128(5))?,
                    1,
                    [7; 32],
                )?,
            ),
        )
        .map_err(|error| format!("prepare: {error}"))?;
    if let Ok(mut stream) = call
        .start(
            // An ordinary turn round, as the agent driver starts it.
            ModelCallContext::new(attempt, CancellationToken::new(), None).with_ordinary_round(),
        )
        .await
    {
        use futures_util::StreamExt as _;
        while stream.next().await.is_some() {}
    }
    Ok(())
}

/// Subscriptions over `paths` on `provider`'s profile test clock.
fn at_review(
    paths: &SubscriptionPaths,
    provider: NativeProvider,
) -> TestResult<NativeSubscriptions> {
    let now = NativeSubscriptions::notice(provider)?.reviewed_at() + 60;
    Ok(NativeSubscriptions::new(paths.clone()).with_clock(Arc::new(
        plakous_model::FixedClock::new(plakous_model::Timestamp::new(now, 0)?),
    )))
}

/// The model's own runtime revalidation at its catalog observation, on the
/// profile's clock: the custodied facts are read and every synchronous
/// check passes.
async fn revalidate(provider: &ResolvedProvider) -> TestResult {
    let observed = provider.initial_authority().observed_at();
    provider
        .model()
        .revalidate_runtime_authority(observed)
        .await?;
    Ok(())
}

/// Custody through `server` over a bound HTTP carrier, as a hosted line
/// reaches its gateway: each exchange is one HTTP request to a loopback
/// listener that serves it as the in-process peer.
async fn bound_http(
    server: crate::gateway::server::RelayServer<InProcessGateway>,
    credential_headers: fn(&str) -> Option<&'static [&'static str]>,
) -> TestResult<GatewayCustody> {
    use plakous_providers::transport::relay_server::Peer;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((io, _)) = listener.accept().await {
            let server = server.clone();
            tokio::spawn(async move {
                let _ = server.serve(io, Peer::InProcess).await;
            });
        }
    });
    Ok(GatewayCustody::with_http_transport(
        Arc::new(Loopback {
            origin: plakous_providers::transport::Origin::loopback_http(
                address.ip(),
                address.port(),
            )?,
            client: plakous_providers::transport::Client::new_http1(
                plakous_providers::transport::Limits::default(),
            )?,
        }),
        plakous_providers::transport::SensitiveBytes::new(b"fixture-key".to_vec()),
        credential_headers,
    )?)
}

/// A bound HTTP port whose fixed gateway origin is one loopback listener.
struct Loopback {
    origin: plakous_providers::transport::Origin,
    client: plakous_providers::transport::Client,
}

impl plakous_model::HttpTransport for Loopback {
    fn send(&self, request: plakous_model::HttpRequest) -> plakous_model::HttpResponseFuture {
        use plakous_model::{HttpResponse, HttpTransportError, HttpTransportErrorKind};
        use plakous_providers::transport::{
            Bytes, ExchangeControl, HeaderMap, HeaderName, HeaderValue, Method, Request,
        };
        let origin = self.origin.clone();
        let client = self.client.clone();
        Box::pin(async move {
            let failed = |kind| HttpTransportError::new(kind, "loopback gateway exchange failed");
            let invalid = || failed(HttpTransportErrorKind::InvalidRequest);
            let path = request
                .url()
                .strip_prefix("http://gateway.invalid")
                .ok_or_else(invalid)?;
            let method = Method::from_bytes(request.method().as_bytes()).map_err(|_| invalid())?;
            let mut headers = HeaderMap::new();
            for (name, value) in request.headers() {
                headers.append(
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?,
                    HeaderValue::from_bytes(value).map_err(|_| invalid())?,
                );
            }
            let request = Request::new(
                origin,
                method,
                path,
                headers,
                Bytes::copy_from_slice(request.body_bytes()),
                client.limits(),
            )
            .map_err(|_| invalid())?;
            let control = ExchangeControl::streaming(
                std::time::Instant::now() + Duration::from_secs(60),
                plakous_providers::transport::CancellationToken::new(),
            );
            let response = client
                .execute(request, control)
                .await
                .map_err(|_| failed(HttpTransportErrorKind::Exchange))?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect();
            let body = futures_util::stream::unfold(response.into_body(), |mut body| async move {
                let chunk = body.next_chunk().await?;
                let chunk = chunk.map(|bytes| bytes.to_vec()).map_err(|_| {
                    HttpTransportError::new(
                        HttpTransportErrorKind::Body,
                        "loopback gateway body failed",
                    )
                });
                Some((chunk, body))
            });
            Ok(HttpResponse::new(status, headers, Box::pin(body)))
        })
    }
}

/// A gateway's custodian that counts the facts and refresh calls reaching
/// it: each is one `POST /v3/facts` or `/v3/refresh` from the caller. From
/// their `from`th read on the facts are what `alter` makes of them.
struct Counted {
    inner: SubscriptionCustodian,
    from: usize,
    alter: Alter,
    facts: std::sync::atomic::AtomicUsize,
    refreshes: std::sync::atomic::AtomicUsize,
}

type Alter = fn(custody::AccountFacts) -> Result<custody::AccountFacts, custody::CustodyError>;

impl Counted {
    fn new(inner: SubscriptionCustodian) -> Arc<Self> {
        Self::altered(inner, 0, Ok)
    }

    fn altered(inner: SubscriptionCustodian, from: usize, alter: Alter) -> Arc<Self> {
        Arc::new(Self {
            inner,
            from,
            alter,
            facts: std::sync::atomic::AtomicUsize::new(0),
            refreshes: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// The `(facts, refresh)` calls since the last take.
    fn take(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.facts.swap(0, Relaxed), self.refreshes.swap(0, Relaxed))
    }
}

impl custody::CredentialCustodian for Counted {
    fn facts<'a>(
        &'a self,
        slot: &'a custody::CustodySlot,
    ) -> custody::CustodyFuture<'a, custody::AccountFacts> {
        let before = self
            .facts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            let facts = self.inner.facts(slot).await?;
            if before + 1 < self.from {
                return Ok(facts);
            }
            (self.alter)(facts)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a custody::CustodySlot,
        request: custody::RefreshRequest,
    ) -> custody::CustodyFuture<'a, custody::AccountFacts> {
        self.refreshes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.refresh(slot, request)
    }

    fn fields<'a>(
        &'a self,
        slot: &'a custody::CustodySlot,
        expected: &'a custody::ExpectedFence,
    ) -> custody::CustodyFuture<'a, custody::CredentialFields> {
        self.inner.fields(slot, expected)
    }
}

/// Whichever read of the facts meets it, `configure` offers a sign-in for a
/// login that is missing and for nothing else.
async fn a_sign_in_is_offered_only_for_a_missing_login(
    inner: &SubscriptionCustodian,
    configure: impl AsyncFn(Arc<Counted>) -> TestResult<Option<GatewaySubscriptionError>>,
) -> TestResult {
    use custody::{AccountFacts, CustodyError, CustodyStatus};
    fn offline(facts: AccountFacts, status: CustodyStatus) -> AccountFacts {
        AccountFacts {
            status,
            profile: facts.profile,
            ..AccountFacts::signed_out(facts.slot)
        }
    }
    // The login is ready and its consent current, for another notice than this
    // build pins.
    let other: Alter = |mut facts| {
        if let Some(profile) = &mut facts.profile {
            profile.contract_revision.push_str(".other");
        }
        Ok(facts)
    };
    let cases: [(&[usize], Alter, bool, &str); 7] = [
        (&[1], other, false, "are of different versions"),
        (
            &[1, 2],
            |_| Err(CustodyError::Busy { retry_after_ms: 1 }),
            false,
            "custodian is busy",
        ),
        (
            &[1, 2],
            |_| Err(CustodyError::Disabled),
            false,
            "custody is disabled",
        ),
        (
            &[1, 2],
            |_| Err(CustodyError::ScopeDenied),
            false,
            "custody scope denied",
        ),
        (
            &[1, 2],
            |facts| Ok(offline(facts, CustodyStatus::SignedOut)),
            true,
            "",
        ),
        (
            &[1, 2],
            |facts| Ok(offline(facts, CustodyStatus::WrittenByNewerBuild)),
            false,
            "",
        ),
        // Nothing is altered before that read, so it configures.
        (&[usize::MAX], |_| Err(CustodyError::Store), false, ""),
    ];
    for (reads, alter, login, reason) in cases {
        for from in reads {
            let failure = configure(Counted::altered(inner.clone(), *from, alter)).await?;
            let case = format!("{reason} from read {from}: {failure:?}");
            assert_eq!(failure.is_none(), *from == usize::MAX, "{case}");
            let Some(failure) = failure else { continue };
            assert_eq!(failure.needs_login(), login, "{case}");
            assert!(failure.to_string().contains(reason), "{case}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_codex_route_offers_a_sign_in_only_for_a_missing_login() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;
    let custodian = SubscriptionCustodian::new(
        NativeSubscriptions::new(paths.clone()),
        NativeProvider::Codex,
    );
    a_sign_in_is_offered_only_for_a_missing_login(&custodian, async |altered| {
        let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
            "codex",
            altered,
            CODEX_UPSTREAM_PINS,
        );
        let server = InProcessGateway::server(custody, upstream.client.clone())
            .with_dial_override("https://chatgpt.com", upstream.origin.clone());
        let gateway =
            GatewayCustody::connect(InProcessGateway::endpoint_for(&server), None, |kind| {
                (kind == "codex").then_some(CODEX_CREDENTIAL_HEADERS)
            })?;
        let read = crate::subscriptions::GatewayCodexCatalog::read(
            &gateway,
            Arc::new(plakous_model::SystemClock),
            "codex",
            request_gate()?,
        );
        Ok(read.await.err())
    })
    .await
}

/// Which failures a sign-in is known to end, by what the gateway's login does
/// about each: it replaces a login that ended, is quarantined or that this
/// build cannot read, and neither one that a newer build wrote nor anything
/// that is no login.
#[test]
fn only_failures_that_a_sign_in_ends_offer_one() -> TestResult {
    use GatewaySubscriptionError as Failure;
    use custody::{AccountFacts, CustodyError, CustodySlot, CustodyStatus};
    use plakous_providers::routes::codex_oauth::NativeCodexAuthError as Codex;
    let slot = CustodySlot::new("codex")?;
    let not_ready = |status| {
        Failure::Custody(CustodyError::NotReady {
            facts: Box::new(AccountFacts {
                status,
                ..AccountFacts::signed_out(slot.clone())
            }),
        })
    };
    let moved = CustodyError::FenceMoved {
        facts: Box::new(AccountFacts::signed_out(slot.clone())),
    };
    #[allow(unused_mut, reason = "a build without the other routes")]
    let mut ends = vec![
        not_ready(CustodyStatus::SignedOut),
        not_ready(CustodyStatus::Revoked),
        not_ready(CustodyStatus::RefreshRequired),
        not_ready(CustodyStatus::Quarantined),
        not_ready(CustodyStatus::LoginRequired),
        not_ready(CustodyStatus::ProfileChanged),
        Failure::AcceptanceRequired,
        Codex::LoginRequired.into(),
        Codex::ProfileChanged.into(),
    ];
    #[allow(unused_mut, reason = "a build without the other routes")]
    let mut stays = vec![
        not_ready(CustodyStatus::WrittenByNewerBuild),
        not_ready(CustodyStatus::Refreshing),
        Failure::OtherNotice,
        Failure::ProfileInactive,
        Failure::ModelNotOffered,
        moved.into(),
        CustodyError::UnknownAccount.into(),
        CustodyError::Unavailable.into(),
        CustodyError::Store.into(),
        Codex::WrittenByNewerBuild.into(),
        Codex::Unavailable.into(),
    ];
    #[cfg(feature = "claude")]
    {
        use plakous_providers::routes::claude_oauth::ClaudeNativeAuthError as Claude;
        stays.push(Claude::InvalidStoredCredential.into());
    }
    #[cfg(feature = "grok")]
    {
        use plakous_providers::routes::supergrok_oauth::XaiNativeAuthError as Grok;
        ends.extend([
            Grok::NotLoggedIn.into(),
            Grok::RefreshQuarantined.into(),
            Grok::StoredCredentialFormatRetired.into(),
        ]);
        stays.extend([
            Grok::StoredCredentialWrittenByNewerBuild.into(),
            Grok::InvalidStoredCredential.into(),
        ]);
    }
    for (login, failures) in [(true, ends), (false, stays)] {
        for failure in failures {
            assert_eq!(failure.needs_login(), login, "{failure:?}");
        }
    }
    Ok(())
}

#[cfg(feature = "anthropic")]
mod anthropic_api;
#[cfg(feature = "grok")]
mod catalog_cache;
mod catalog_share;
#[cfg(feature = "claude")]
mod claude;
#[cfg(feature = "claude")]
mod durability;
#[cfg(feature = "grok")]
mod grok;
#[cfg(feature = "grok")]
mod grok_catalog_share;
#[cfg(feature = "openrouter")]
mod openrouter;
#[cfg(feature = "xai")]
mod xai_api;

/// Custody through an in-process gateway that serves the Codex logins of
/// `paths` and dials the production origin at `upstream`.
fn gateway_custody(
    paths: &SubscriptionPaths,
    upstream: &Upstream,
) -> TestResult<crate::custody::Custody> {
    let custodian = SubscriptionCustodian::new(
        NativeSubscriptions::new(paths.clone()),
        NativeProvider::Codex,
    );
    let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
        "codex",
        Arc::new(custodian),
        CODEX_UPSTREAM_PINS,
    );
    let server = InProcessGateway::server(custody, upstream.client.clone())
        .with_dial_override("https://chatgpt.com", upstream.origin.clone());
    let gateway = GatewayCustody::connect(InProcessGateway::endpoint_for(&server), None, |kind| {
        (kind == "codex").then_some(CODEX_CREDENTIAL_HEADERS)
    })?;
    Ok(gateway.custody())
}

#[tokio::test]
async fn a_codex_session_reopens_through_a_gateway_with_an_equal_binding_and_identical_bytes()
-> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;

    // Bound under direct custody: the route keeps its production origin and
    // its client dials the fixture, exactly as the gateway's upstream does.
    let mut direct = NativeSubscriptions::new(paths.clone());
    let dialing = plakous_providers::transport::Client::new_http1(
        plakous_providers::transport::Limits::default(),
    )?
    .with_test_dial_override(
        plakous_providers::transport::Origin::parse(CHATGPT)?,
        upstream.origin.clone(),
        upstream.client.clone(),
    );
    direct.codex_test_transport = Some((
        dialing,
        plakous_providers::routes::openai_api::EndpointOrigin::parse(CHATGPT)?,
    ));
    let bound = direct
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    dispatch_once(&bound).await?;
    let usage_direct = direct.subscription_usage(NativeProvider::Codex).await;
    let direct_requests = upstream.take();

    // Reopened through a gateway over the same store.
    let gateway =
        NativeSubscriptions::new(paths.clone()).with_custody(&gateway_custody(&paths, &upstream)?);
    let status = gateway.status(NativeProvider::Codex).await?;
    assert_eq!(status, direct.status(NativeProvider::Codex).await?);
    let reopened = gateway
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    assert_eq!(binding(&reopened)?, binding(&bound)?);
    dispatch_once(&reopened).await?;
    let usage_gateway = gateway.subscription_usage(NativeProvider::Codex).await;
    let gateway_requests = upstream.take();

    // Catalog GET, Responses POST and usage GET, in order, byte for byte
    // with the same header order.
    assert_eq!(direct_requests.len(), 3, "{direct_requests:?}");
    assert_eq!(gateway_requests.len(), direct_requests.len());
    for (direct, relayed) in direct_requests.iter().zip(&gateway_requests) {
        assert_eq!(
            String::from_utf8_lossy(relayed),
            String::from_utf8_lossy(direct)
        );
    }
    assert!(
        direct_requests[1].starts_with(b"POST /backend-api/codex/responses "),
        "{}",
        String::from_utf8_lossy(&direct_requests[1])
    );
    for usage in [usage_direct, usage_gateway] {
        assert!(
            matches!(usage, plakous_model::SubscriptionUsageRead::Snapshot(_)),
            "{usage:?}"
        );
    }

    // The gateway host never opened or wrote the store, and its store
    // operations refuse.
    assert_eq!(
        gateway.named_accounts(NativeProvider::Codex).await.err(),
        Some(NativeSubscriptionError::GatewayCustody)
    );
    assert_eq!(
        gateway.logout_local(NativeProvider::Codex).await.err(),
        Some(NativeSubscriptionError::GatewayCustody)
    );
    Ok(())
}

fn advertised_gateway_endpoint(
    server: crate::gateway::server::RelayServer<InProcessGateway>,
    versions: Vec<u16>,
) -> TestResult<crate::gateway::GatewayEndpoint> {
    use std::sync::atomic::{AtomicBool, Ordering};

    use plakous_providers::gateway::protocol::{VersionsReply, call};
    use tokio::io::AsyncBufReadExt as _;

    use crate::gateway::server::Peer;
    use crate::gateway::{GatewayEndpoint, InMemoryGateway};

    let unsupported = versions == [2];
    let body = call::encode(&VersionsReply {
        versions,
        instance: server.instance().clone(),
    })?;
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len(),
    )
    .into_bytes();
    reply.extend(body);
    let first = AtomicBool::new(true);
    Ok(GatewayEndpoint::InMemory(InMemoryGateway::new(
        move |mut io| {
            if unsupported || first.swap(false, Ordering::Relaxed) {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(&mut io);
                    let mut line = String::new();
                    reader.read_line(&mut line).await?;
                    assert_eq!(line, "GET /versions HTTP/1.1\r\n");
                    while line != "\r\n" {
                        line.clear();
                        assert_ne!(reader.read_line(&mut line).await?, 0);
                    }
                    io.write_all(&reply).await?;
                    io.shutdown().await
                });
            } else {
                let server = server.clone();
                tokio::spawn(async move {
                    let _ = server.serve(io, Peer::InProcess).await;
                });
            }
        },
    )))
}

mod versions;

#[tokio::test]
async fn a_gateway_host_never_creates_the_subscription_store() -> TestResult {
    let root = tempfile::tempdir()?;
    let gateway_paths = SubscriptionPaths::from_xdg_state_home(root.path().join("gateway"))?;
    seed(&gateway_paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;
    let host_root = root.path().join("host");
    let custody = gateway_custody(&gateway_paths, &upstream)?;
    // The host's own paths name an absent root; it is never created.
    let host = NativeSubscriptions::new(SubscriptionPaths::from_xdg_state_home(&host_root)?)
        .with_custody(&custody);
    let gateway = NativeSubscriptions::new(gateway_paths).with_custody(&custody);
    assert_eq!(
        host.status(NativeProvider::Codex).await?,
        gateway.status(NativeProvider::Codex).await?
    );
    host.resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    assert!(!host_root.exists());
    Ok(())
}

/// A gateway-custodied catalog is one GET through the gateway, and it
/// writes neither the host's state nor the gateway's local snapshot.
#[tokio::test]
async fn a_gateway_catalog_writes_no_host_or_gateway_snapshot() -> TestResult {
    let root = tempfile::tempdir()?;
    let gateway_paths = SubscriptionPaths::from_xdg_state_home(root.path().join("gateway"))?;
    seed(&gateway_paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;
    let custody = gateway_custody(&gateway_paths, &upstream)?;
    let host_state = root.path().join("host-state");
    let host = NativeSubscriptions::new(SubscriptionPaths::from_xdg_state_home(&host_state)?)
        .with_custody(&custody);

    let live = host.model_catalog(NativeProvider::Codex).await?;
    let requests = upstream.take();
    assert_eq!(requests.len(), 1);
    let expected_request = format!(
        "GET /backend-api/codex/models?client_version={} HTTP/1.1\r\n",
        plakous_providers::routes::codex_oauth::OPENAI_CODEX_REFERENCE_CLIENT_VERSION,
    );
    assert!(requests[0].starts_with(expected_request.as_bytes()));
    assert!(live.models().iter().any(|model| model.exact_id() == MODEL));
    assert_eq!(live.publication_skipped(), None);
    assert!(!host_state.exists());
    assert!(
        !root
            .path()
            .join("gateway/plakous/subscriptions/catalog/codex.json")
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn a_dispatch_and_a_rejection_during_a_claimed_refresh_answer_the_settled_login() -> TestResult
{
    use plakous_providers::auth::custody::{
        CredentialCustodian as _, CustodySlot, CustodyStatus, RefreshRequest,
    };

    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let custodian = Arc::new(SubscriptionCustodian::new(
        NativeSubscriptions::new(paths.clone()),
        NativeProvider::Codex,
    ));
    let slot = CustodySlot::new("codex")?;
    let facts = custodian.facts(&slot).await?;
    let expected = facts.expected_fence().ok_or("no fence")?;

    // Another holder claims a refresh of that generation and holds it.
    let store = crate::subscriptions::state::tests::child_catalog::codex_store(&paths)?;
    let fence = store.load()?.ok_or("no record")?;
    let payload = {
        let lease = store.acquire_ready(&fence)?;
        lease.payload().expose_secret().to_vec()
    };
    let claim = store.begin_refresh(&fence)?.start();
    assert_eq!(
        custodian.facts(&slot).await?.status,
        CustodyStatus::Refreshing
    );

    // The dispatch-time refresh and a 401's refresh arrive during the claim.
    let dispatch = {
        let (custodian, slot) = (Arc::clone(&custodian), slot.clone());
        tokio::spawn(async move {
            custodian
                .refresh(&slot, RefreshRequest::IfDue { expected })
                .await
        })
    };
    let rejection = {
        let (custodian, slot) = (Arc::clone(&custodian), slot.clone());
        let selection_epoch_digest = facts.selection_epoch_digest;
        tokio::spawn(async move {
            custodian
                .refresh(
                    &slot,
                    RefreshRequest::AfterRejection {
                        rejected: expected,
                        selection_epoch_digest,
                    },
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!dispatch.is_finished(), "the dispatch waits for the claim");
    let settled = claim.fence().generation().next()?;
    store.complete_refresh(
        claim,
        plakous_providers::auth::CredentialRecord::new(
            fence.profile_id().clone(),
            fence.account_binding().clone(),
            settled,
            plakous_providers::auth::CredentialStatus::Ready,
            plakous_providers::auth::SecretBytes::new(payload),
        )?,
    )?;
    for answer in [dispatch.await??, rejection.await??] {
        assert_eq!(answer.status, CustodyStatus::Ready);
        assert_eq!(answer.generation, Some(settled));
        assert_eq!(answer.account_binding, Some(expected.account_binding));
    }
    Ok(())
}

#[tokio::test]
async fn a_named_codex_session_reopens_through_a_gateway_over_its_named_slot() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(
        &crate::subscriptions::state::tests::child_catalog::named_account(
            &paths,
            NativeProvider::Codex,
            "work",
        )?,
        super::super::unix_now()?,
    )?;
    let upstream = upstream().await?;

    let mut direct =
        NativeSubscriptions::new(paths.clone()).for_named_account(NativeProvider::Codex, "work")?;
    let dialing = plakous_providers::transport::Client::new_http1(
        plakous_providers::transport::Limits::default(),
    )?
    .with_test_dial_override(
        plakous_providers::transport::Origin::parse(CHATGPT)?,
        upstream.origin.clone(),
        upstream.client.clone(),
    );
    direct.codex_test_transport = Some((
        dialing,
        plakous_providers::routes::openai_api::EndpointOrigin::parse(CHATGPT)?,
    ));
    let bound = direct
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    dispatch_once(&bound).await?;
    let direct_requests = upstream.take();

    // The account is `codex/work`: the gateway adopts the same named slot in
    // place, so the authority digest over its path is the one bound.
    let gateway = NativeSubscriptions::new(paths.clone())
        .for_named_account(NativeProvider::Codex, "work")?
        .with_custody(&gateway_custody(&paths, &upstream)?);
    assert_eq!(
        gateway.status(NativeProvider::Codex).await?,
        direct.status(NativeProvider::Codex).await?
    );
    let reopened = gateway
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    assert_eq!(binding(&reopened)?, binding(&bound)?);
    dispatch_once(&reopened).await?;
    let gateway_requests = upstream.take();
    assert_eq!(direct_requests.len(), 2, "{direct_requests:?}");
    assert_eq!(gateway_requests.len(), direct_requests.len());
    for (direct, relayed) in direct_requests.iter().zip(&gateway_requests) {
        assert_eq!(
            String::from_utf8_lossy(relayed),
            String::from_utf8_lossy(direct)
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_quarantined_login_reports_its_status_and_refuses_fields_not_ready() -> TestResult {
    use plakous_providers::auth::custody::{
        CredentialCustodian as _, CustodyError, CustodySlot, CustodyStatus,
    };
    use plakous_providers::gateway::protocol::facts::CredentialStatus;
    use plakous_providers::gateway::protocol::refusal::GatewayRefusal;

    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let custodian = SubscriptionCustodian::new(
        NativeSubscriptions::new(paths.clone()),
        NativeProvider::Codex,
    );
    let slot = CustodySlot::new("codex")?;
    let expected = custodian
        .facts(&slot)
        .await?
        .expected_fence()
        .ok_or("no fence")?;

    // A refresh claimed and then abandoned leaves the login quarantined.
    let store = crate::subscriptions::state::tests::child_catalog::codex_store(&paths)?;
    drop(
        store
            .begin_refresh(&store.load()?.ok_or("no record")?)?
            .start(),
    );

    let facts = custodian.facts(&slot).await?;
    assert_eq!(facts.status, CustodyStatus::Quarantined);
    assert!(facts.profile.is_some());
    let refusal = custodian.fields(&slot, &expected).await.err();
    let Some(CustodyError::NotReady { facts }) = &refusal else {
        return Err(format!("a quarantined login supplied fields: {refusal:?}").into());
    };
    assert_eq!(facts.status, CustodyStatus::Quarantined);
    let instance = new_instance().ok_or("instance")?;
    assert_eq!(
        custody::gateway::gateway_refusal(refusal.as_ref().ok_or("refusal")?, &instance),
        GatewayRefusal::CredentialNotReady {
            status: CredentialStatus::Quarantined
        }
    );
    Ok(())
}

/// Gateway calls of one Codex session: its configure, then two tool rounds
/// (the model's runtime revalidation and one Responses dispatch, then the
/// next round's revalidation).
#[tokio::test]
async fn a_codex_session_asks_the_gateway_once_per_setup_and_not_again_per_round() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;
    let counted = Counted::new(SubscriptionCustodian::new(
        NativeSubscriptions::new(paths.clone()),
        NativeProvider::Codex,
    ));
    let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
        "codex",
        counted.clone(),
        CODEX_UPSTREAM_PINS,
    );
    let server = InProcessGateway::server(custody, upstream.client.clone())
        .with_dial_override("https://chatgpt.com", upstream.origin.clone());
    let gateway = bound_http(server, |kind| {
        (kind == "codex").then_some(CODEX_CREDENTIAL_HEADERS)
    })
    .await?;
    let subscriptions = NativeSubscriptions::new(paths.clone()).with_custody(&gateway.custody());
    let provider = subscriptions
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    let configure = counted.take();
    let observed = provider.initial_authority().observed_at();
    // The fixture dispatches one turn; the second round's entry is its
    // revalidation.
    let mut rounds = Vec::new();
    for dispatch in [true, false] {
        provider
            .model()
            .revalidate_runtime_authority(observed)
            .await?;
        if dispatch {
            dispatch_once(&provider).await?;
        }
        rounds.push(counted.take());
    }
    eprintln!("codex gateway calls (facts, refresh): configure {configure:?}, rounds {rounds:?}");
    // Before the facts cache and due check: configure (6, 1), the round
    // (4, 1) and the next round's entry (2, 0).
    assert_eq!(configure, (1, 0));
    assert_eq!(rounds, [(0, 0), (0, 0)]);
    Ok(())
}

/// A Codex fold certifies the reference client's ceil(bytes / 4) count, so a
/// summary request of 300 KB, past the window counted one token per byte,
/// still fits when no usage anchor covers its freshly rendered items.
#[tokio::test]
async fn an_unanchored_codex_fold_is_bounded_by_the_reference_client_count() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, super::super::unix_now()?)?;
    let upstream = upstream().await?;
    let mut direct = NativeSubscriptions::new(paths.clone());
    direct.codex_test_transport = Some((
        plakous_providers::transport::Client::new_http1(
            plakous_providers::transport::Limits::default(),
        )?
        .with_test_dial_override(
            plakous_providers::transport::Origin::parse(CHATGPT)?,
            upstream.origin.clone(),
            upstream.client.clone(),
        ),
        plakous_providers::routes::openai_api::EndpointOrigin::parse(CHATGPT)?,
    ));
    let provider = direct
        .resolve_turn_scoped_provider(selection()?, limits()?, SessionLineage::Root)
        .await?;
    let authority = provider.initial_authority().clone();
    let observed = authority.observed_at();
    let configured = provider.configured_model();
    let request = ModelRequest::builder(
        configured.configuration().selected_identity(),
        configured.configuration().effective_identity(),
        ConversationView::from_items(vec![ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(6))?,
            Actor::User,
            vec![ContentBlock::Text(TextBlock::new(
                "x".repeat(300_000),
                None,
            )?)],
            Provenance::UserInput,
        )?])?,
        RequestMetadata::for_turn(
            RunId::try_from(Uuid::from_u128(1))?,
            TurnId::try_from(Uuid::from_u128(2))?,
            AttemptId::try_from(Uuid::from_u128(3))?,
            observed,
        ),
    )
    .resolved_harness_plan_identity(plakous_model::Digest::sha256(
        plakous_model::DigestDomain::ResolvedHarnessPlan,
        1,
        &[b"fixture-harness-plan"],
    )?)
    .build()?;
    let descriptor = provider.model.descriptor();
    let plan = descriptor.validate_request(request)?;
    let model = provider.model();
    let _root = Arc::clone(&model).begin_operation_root(ModelOperationRoot::Turn(
        TurnId::try_from(Uuid::from_u128(2))?,
    ))?;
    let call = Arc::clone(&model)
        .prepare_call(
            plan.clone(),
            ModelPreparationContext::new(authority, observed)
                .with_required_input_bound()
                .with_cache_affinity(ModelCacheAffinity::from_runtime_entropy(
                    SessionId::try_from(Uuid::from_u128(4))?,
                    BranchId::try_from(Uuid::from_u128(5))?,
                    1,
                    [7; 32],
                )?),
        )
        .map_err(|error| format!("prepare: {error}"))?;
    let projection = call.record().projection();
    let tokens = projection.token_projection();
    assert!(tokens.wire_size() > 300_000);
    assert_eq!(
        tokens
            .observation()
            .map(plakous_model::CountObservation::tokens),
        Some(tokens.wire_size().div_ceil(4))
    );
    let status = call.record().context_status(descriptor, &plan, observed)?;
    assert!(
        matches!(status.kind(), plakous_model::ContextStatusKind::Fits { .. }),
        "{:?}",
        status.kind()
    );
    Ok(())
}
