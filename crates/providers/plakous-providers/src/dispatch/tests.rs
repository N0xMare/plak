use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};

use plakous_model::subscription_limit::{
    InMemorySubscriptionRequestGate, SubscriptionRequestGate, SubscriptionRequestLimits,
    SystemSubscriptionGateClock,
};
use plakous_model::{
    AttemptId, DigestDomain, FinishDetails, FinishReason, ModelResponse, ModelStreamActivity,
    PreparedCacheUse, ValidatedRequestPlan,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::retry::ReplaySafety;
use super::*;
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, RefreshRequest,
};
use crate::auth::{CompatibilityDrift, CredentialGeneration};
use crate::codec::{LowerCx, LowerError, Prepared, Progress, ProviderErrorFacts, StreamDecoder};
use crate::registry::{
    Api, AuthSpec, CacheKey, ChatCompat, Compat, HeaderList, ReasoningField, RecordSpec, RouteHooks,
};
use crate::transport::SseMessage;

// ---------------------------------------------------------------- custody

/// Holds one Ready credential. A refresh after rejection moves to
/// `next_generation` when set; `after_fields` replaces the facts right after
/// the first fields are handed out, as a rotation during attempt 1 would.
struct FakeCustodian {
    facts: Mutex<AccountFacts>,
    next_generation: Option<u64>,
    after_fields: Mutex<Option<AccountFacts>>,
    rejections: Mutex<u32>,
}

fn facts(generation: u64, account: u8) -> AccountFacts {
    let mut facts = AccountFacts::signed_out(CustodySlot::new("codex").unwrap());
    facts.status = CustodyStatus::Ready;
    facts.generation = Some(CredentialGeneration::new(generation).unwrap());
    facts.account_binding = Some(IdentityDigest::from_bytes([account; 32]));
    facts
}

impl FakeCustodian {
    fn new(next_generation: Option<u64>) -> Arc<Self> {
        Self::rotating(next_generation, None)
    }

    fn rotating(next_generation: Option<u64>, after_fields: Option<AccountFacts>) -> Arc<Self> {
        Arc::new(Self {
            facts: Mutex::new(facts(1, 7)),
            next_generation,
            after_fields: Mutex::new(after_fields),
            rejections: Mutex::new(0),
        })
    }

    fn rejections(&self) -> u32 {
        *self.rejections.lock().unwrap()
    }
}

impl CredentialCustodian for FakeCustodian {
    fn facts<'a>(&'a self, _: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        let facts = self.facts.lock().unwrap().clone();
        Box::pin(async move { Ok(facts) })
    }

    fn refresh<'a>(
        &'a self,
        _: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        let mut facts = self.facts.lock().unwrap();
        if let RefreshRequest::AfterRejection { .. } = request {
            *self.rejections.lock().unwrap() += 1;
            if let Some(next) = self.next_generation {
                *facts = self::facts(next, 7);
            }
        }
        let facts = facts.clone();
        Box::pin(async move { Ok(facts) })
    }

    fn fields<'a>(
        &'a self,
        _: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        let mut facts = self.facts.lock().unwrap();
        let checked = facts.check_fence(expected);
        if checked.is_ok()
            && let Some(rotated) = self.after_fields.lock().unwrap().take()
        {
            *facts = rotated;
        }
        Box::pin(async move { checked.map(|()| CredentialFields::new()) })
    }
}

fn gate() -> Arc<InMemorySubscriptionRequestGate> {
    Arc::new(InMemorySubscriptionRequestGate::new(
        SubscriptionRequestLimits::new(0, 0, 64, 1 << 40, None, 0).unwrap(),
        Arc::new(SystemSubscriptionGateClock::default()),
    ))
}

fn dispatched(gate: &InMemorySubscriptionRequestGate) -> u32 {
    gate.snapshot()
        .unwrap()
        .class(SubscriptionRequestClass::Inference)
        .dispatched()
}

fn guard(
    custodian: Arc<FakeCustodian>,
    gate: &Arc<InMemorySubscriptionRequestGate>,
) -> DispatchGuard {
    DispatchGuard::new(
        custodian,
        CustodySlot::new("codex").unwrap(),
        Some(Arc::clone(gate) as Arc<dyn SubscriptionRequestGate>),
    )
}

#[tokio::test]
async fn revoked_facts_may_omit_identity_but_cannot_switch_accounts_or_slots() {
    let custodian = FakeCustodian::new(None);
    let guard = guard(custodian.clone(), &gate()).bind(facts(1, 7));
    let mut revoked = AccountFacts::signed_out(CustodySlot::new("codex").unwrap());
    revoked.status = CustodyStatus::Revoked;
    *custodian.facts.lock().unwrap() = revoked.clone();
    assert_eq!(guard.facts().await.unwrap().status, CustodyStatus::Revoked);
    let mut foreign = revoked.clone();
    foreign.account_binding = facts(2, 8).account_binding;
    let mut other_slot = revoked.clone();
    other_slot.slot = CustodySlot::new("other").unwrap();
    revoked.status = CustodyStatus::Ready;
    for changed in [foreign, other_slot, revoked] {
        *custodian.facts.lock().unwrap() = changed;
        assert!(matches!(
            guard.facts().await,
            Err(GuardError::Custody(CustodyError::AccountChanged))
        ));
    }
}

// ------------------------------------------------------------ codec, route

/// A minimal SSE grammar: every frame is an observation; `done` ends the
/// response, and a stream without it is truncated.
struct TestCodec;

struct TestDecoder {
    done: bool,
    progress: Option<Progress>,
}

impl WireCodec for TestCodec {
    fn api(&self) -> Api {
        Api::Chat
    }

    fn prepare(&self, _: &ValidatedRequestPlan, _: &LowerCx<'_>) -> Result<Prepared, LowerError> {
        Err(LowerError::invalid("the matrix sends pre-sealed bytes"))
    }

    fn recover(
        &self,
        _: &str,
        _: &DecodeCx<'_>,
        _: &plakous_model::ResolvedModelDescriptor,
        _: Option<plakous_model::ModelProviderRequestId>,
    ) -> Option<Box<dyn StreamDecoder>> {
        None
    }

    fn provider_error(&self, _: u16, body: &[u8]) -> ProviderErrorFacts {
        ProviderErrorFacts::from_error_body(body)
    }
}

impl StreamDecoder for TestDecoder {
    fn push(&mut self, frame: SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let in_band = |kind, class| {
            Err(DecodeError::in_band(
                ModelError::new(kind, "in band"),
                Some(class),
            ))
        };
        self.progress = Some(Progress::Event);
        match frame.data() {
            "done" => self.done = true,
            // Suppressed tool input: progress with no event.
            "tool" => self.progress = Some(Progress::ToolInput),
            "answer" => out.push(ModelEvent::TextDelta(plakous_model::TextDelta::new(
                plakous_model::OutputLocation::new(0, 0),
                b"a".to_vec(),
            ))),
            "server_error" => return in_band(ModelErrorKind::Unavailable, InBand::ServerError),
            "deadline" => return in_band(ModelErrorKind::Timeout, InBand::Deadline),
            _ => out.push(ModelEvent::StreamActivity(ModelStreamActivity::default())),
        }
        if frame.data() == "answer" {
            self.progress = Some(Progress::Answer);
        }
        Ok(())
    }

    fn progress(&self) -> Option<Progress> {
        self.progress
    }

    fn finish(self: Box<Self>) -> Result<ModelResponse, DecodeError> {
        if !self.done {
            return Err(DecodeError::incomplete());
        }
        Ok(ModelResponse::new(
            Vec::new(),
            FinishDetails::new(FinishReason::Stop, None),
            None,
            None,
            Digest::sha256(DigestDomain::Blob, 1, &[b"plan"]).unwrap(),
        ))
    }
}

/// The `SuperGrok` shape: a 426 naming the client version is drift.
fn version_gate(_: &str, status: u16, _: &Headers, body: &[u8]) -> Option<ModelError> {
    (status == 426 && body.windows(14).any(|window| window == b"client_version"))
        .then(|| errors::compatibility_drift(&CompatibilityDrift::VersionGate, "SuperGrok"))
}

const fn route(hooks: RouteHooks) -> RouteSpec {
    RouteSpec {
        route: "test.matrix",
        protocol: "chat",
        account_kind: "codex",
        origin: "https://example.invalid",
        path: "/v1/turn",
        auth: AuthSpec::ApiKey {
            header: KeyHeaderForm::Bearer,
        },
        pins: &[],
        compat: Compat::Chat(ChatCompat {
            output_limit_field: "max_tokens",
            exact_reasoning_replay: false,
            reasoning_field: ReasoningField::Reasoning,
            disabled_reasoning_enabled_false: false,
            tool_choice_none_omits_tools: false,
            tool_choice_auto_uses_default: false,
            tool_strict: false,
            prompt_cache: CacheKey::None,
        }),
        hooks,
        record: RecordSpec {
            family: "chat",
            lowering_revision: "test",
            projection_revision: "test",
            accounting_revision: "test",
            wire_domain: b"test",
            output_field: "max_tokens",
            image_maximum: None,
            missing_measurement: None,
        },
        review_due_unix: 0,
    }
}

static PLAIN: RouteSpec = route(RouteHooks::NONE);
static WRAPPED: RouteSpec = route(RouteHooks {
    wrapped_overload: true,
    ..RouteHooks::NONE
});
static UNTYPED: RouteSpec = route(RouteHooks {
    untyped_stream: true,
    ..RouteHooks::NONE
});
static SUPERGROK: RouteSpec = route(RouteHooks {
    headers: RouteHooks::NONE.headers,
    finalize_body: None,
    classify_error: Some(version_gate),
    wrapped_overload: false,
    untyped_stream: false,
    input_tokens: None,
});

// ------------------------------------------------------------------- peer

/// What the synthetic peer does with one connection.
#[derive(Clone, Copy, Debug)]
enum Peer {
    /// A complete stream.
    Ok,
    /// This status with a JSON error body.
    Status(u16),
    /// Reads the head only and drops the socket with the body unread.
    CutDuringRequest,
    /// Reads the whole request and closes without a head.
    ResetBeforeHead,
    /// Reads the whole request and never answers.
    StallBeforeHead,
    /// Sends a 200 head and closes with no body.
    CutAfterHead,
    /// Sends one frame of a longer framed body, then closes.
    CutMidBody,
    /// Sends one frame and goes silent.
    StallMidBody,
    /// A Codex 401 `authentication_error` wrapping an upstream 503.
    WrappedOverload,
    /// A 200 whose body is JSON, not an event stream.
    JsonOk,
    /// A 200 event stream with these frames.
    Sse(&'static str),
    /// A complete stream whose head names no media type.
    UntypedOk,
    /// A 200 event stream with these frames, then only keepalive comments.
    Keepalives(&'static str),
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<usize> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    Ok(String::from_utf8_lossy(&head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0))
}

async fn serve(mut stream: TcpStream, action: Peer) -> std::io::Result<()> {
    let length = read_request(&mut stream).await?;
    if let Peer::CutDuringRequest = action {
        return Ok(());
    }
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await?;
    let hold = || sleep(Duration::from_secs(30));
    let sse = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    match action {
        Peer::Ok => {
            let reply = format!("{sse}data: delta\n\ndata: done\n\n");
            stream.write_all(reply.as_bytes()).await?;
        }
        Peer::Status(status) => {
            let body = if status == 426 {
                r#"{"error":{"code":"client_version","message":"upgrade"}}"#
            } else {
                r#"{"error":{"type":"refused","message":"no"}}"#
            };
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await?;
        }
        Peer::WrappedOverload | Peer::JsonOk => {
            let (status, body) = if let Peer::JsonOk = action {
                ("200 OK", r#"{"id":"resp","output":[]}"#)
            } else {
                (
                    "401 Unauthorized",
                    r#"{"error":{"type":"authentication_error","message":"authentication failed (status=503): Too many concurrent requests"}}"#,
                )
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await?;
        }
        Peer::UntypedOk => {
            let reply = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\ndata: delta\n\ndata: done\n\n";
            stream.write_all(reply.as_bytes()).await?;
        }
        Peer::Sse(frames) => {
            stream
                .write_all(format!("{sse}{frames}").as_bytes())
                .await?;
        }
        Peer::Keepalives(frames) => {
            stream
                .write_all(format!("{sse}{frames}").as_bytes())
                .await?;
            for _ in 0..600 {
                sleep(Duration::from_millis(50)).await;
                stream.write_all(b": keepalive\n\n").await?;
            }
        }
        Peer::CutDuringRequest | Peer::ResetBeforeHead => {}
        Peer::StallBeforeHead => hold().await,
        Peer::CutAfterHead => stream.write_all(sse.as_bytes()).await?,
        Peer::CutMidBody => {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                        content-length: 4096\r\n\r\ndata: delta\n\n";
            stream.write_all(head.as_bytes()).await?;
        }
        Peer::StallMidBody => {
            stream
                .write_all(format!("{sse}data: delta\n\n").as_bytes())
                .await?;
            hold().await;
        }
    }
    stream.flush().await
}

/// A loopback peer that plays `script` on successive connections and then
/// answers every later one with a complete stream.
async fn peer(script: Vec<Peer>) -> (Origin, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let index = accepted.fetch_add(1, Ordering::SeqCst);
            let action = script.get(index).copied().unwrap_or(Peer::Ok);
            tokio::spawn(serve(stream, action));
        }
    });
    let origin = Origin::loopback_http(IpAddr::V4(Ipv4Addr::LOCALHOST), port).unwrap();
    (origin, connections)
}

/// A loopback origin nothing listens on: every connect is refused.
async fn refusing() -> Origin {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    Origin::loopback_http(IpAddr::V4(Ipv4Addr::LOCALHOST), port).unwrap()
}

// ----------------------------------------------------------------- runner

fn no_wait(_: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(std::future::ready(()))
}

/// What one logical call did, as the peer, the gate and the caller saw it.
struct Outcome {
    sent: Vec<Sent>,
    dispatched: u32,
    retries: Vec<plakous_model::ModelRetry>,
    activity: Vec<ModelStreamActivity>,
    /// Whether an activity fact reported output before any content event.
    output_before_content: bool,
    result: Result<ModelResponse, ModelError>,
}

struct Case {
    route: &'static RouteSpec,
    safety: ReplaySafety,
    body: usize,
    custodian: Arc<FakeCustodian>,
    stall: Duration,
}

impl Case {
    fn new(safety: ReplaySafety) -> Self {
        Self {
            route: &PLAIN,
            safety,
            body: 64,
            custodian: FakeCustodian::new(None),
            stall: DispatchLimits::default().stall,
        }
    }

    async fn run(self, origin: Origin) -> Outcome {
        self.run_with(
            origin,
            Arc::new(|_, _| {
                Box::new(TestDecoder {
                    done: false,
                    progress: None,
                })
            }),
        )
        .await
    }

    async fn run_with(self, origin: Origin, decoder: DecoderFactory) -> Outcome {
        let gate = gate();
        let dispatch = Dispatch {
            spec: self.route,
            limits: DispatchLimits {
                stall: self.stall,
                ..DispatchLimits::default()
            },
            codec: &TestCodec,
            lowered: Arc::new(Lowered {
                body: vec![b'x'; self.body],
                replay_safety: self.safety,
                output_limit: None,
                cache_use: PreparedCacheUse::None,
                image_count: 0,
            }),
            headers: HeaderList::new(),
            guard: guard(Arc::clone(&self.custodian), &gate).for_call(),
            transport: RouteTransport::direct(),
            class: SubscriptionRequestClass::Inference,
            model: "m".to_owned(),
            account: None,
            decoder,
            recovery_decoder: None,
            endpoint: None,
        };
        let call = ModelCallContext::new(
            AttemptId::try_from(uuid::Uuid::from_u128(7)).unwrap(),
            CancellationToken::new(),
            None,
        )
        .with_ordinary_round()
        .with_dispatch_timeout(Duration::from_secs(1));
        let client = Client::new_http1(Limits {
            response_body_timeout: Duration::from_millis(300),
            ..Limits::for_streaming_inference()
        })
        .unwrap();
        let (stream, log) = start(dispatch, call, client, origin, no_wait)
            .await
            .unwrap();
        let mut retries = Vec::new();
        let mut activity = Vec::new();
        let mut content = false;
        let mut output_before_content = false;
        let mut result = Err(ModelError::incomplete());
        for item in stream.collect::<Vec<_>>().await {
            match item {
                Ok(ModelEvent::Retry(retry)) => retries.push(retry),
                Ok(ModelEvent::ResponseCompleted(response)) => result = Ok(response),
                Ok(ModelEvent::StreamActivity(facts)) => {
                    output_before_content |= facts.output_started && !content;
                    activity.push(facts);
                }
                Ok(ModelEvent::TextDelta(_)) => content = true,
                Ok(_) => {}
                Err(error) => result = Err(error),
            }
        }
        let sent = log.lock().unwrap().clone();
        Outcome {
            sent,
            dispatched: dispatched(&gate),
            retries,
            activity,
            output_before_content,
            result,
        }
    }
}

#[cfg(any(feature = "responses", feature = "chat-completions"))]
pub(crate) async fn assert_terminal_stream(source: &'static str, decoder: DecoderFactory) {
    let (origin, connections) = peer(vec![Peer::Sse(source)]).await;
    let outcome = Case::new(ReplaySafety::CostOnly)
        .run_with(origin, decoder)
        .await;
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.retries.len(), 0);
    assert_eq!(
        outcome.result.unwrap_err().kind(),
        ModelErrorKind::Unavailable
    );
}

#[cfg(feature = "openai")]
pub(crate) fn changed_account_guard() -> DispatchGuard {
    let custodian = FakeCustodian::new(None);
    let guard = guard(custodian.clone(), &gate()).bind(facts(1, 7));
    *custodian.facts.lock().unwrap() = facts(2, 8);
    guard
}

// ------------------------------------------------------------ retry matrix

const M: TransmissionFact = TransmissionFact::MayHaveTransmitted;
const I: TransmissionFact = TransmissionFact::RequestIncomplete;
const N: TransmissionFact = TransmissionFact::NotStarted;
const UNSENT: Option<ModelDispatchRetry> = Some(ModelDispatchRetry::ProvenUnsent);
const REFUSED: Option<ModelDispatchRetry> = Some(ModelDispatchRetry::Refused);
const REPLAY: Option<ModelDispatchRetry> = Some(ModelDispatchRetry::PolicyReplay);
const BIG: usize = 24 * 1024 * 1024;

struct Row {
    name: &'static str,
    script: &'static [Peer],
    safety: ReplaySafety,
    body: usize,
    /// Each attempt's transmission fact and the authority for the next.
    sent: &'static [(TransmissionFact, Option<ModelDispatchRetry>)],
    /// Permits the gate still counts as dispatched.
    dispatched: u32,
    /// Why the final notice declined; `None` when none declined.
    declined: Option<ModelRetryDeclineReason>,
    /// Whether the first replay discarded delivered output.
    discarded: bool,
}

fn row(
    name: &'static str,
    script: &'static [Peer],
    safety: ReplaySafety,
    sent: &'static [(TransmissionFact, Option<ModelDispatchRetry>)],
    declined: Option<ModelRetryDeclineReason>,
) -> Row {
    Row {
        name,
        script,
        safety,
        body: 64,
        sent,
        dispatched: u32::try_from(sent.iter().filter(|(fact, _)| *fact != N).count()).unwrap(),
        declined,
        discarded: false,
    }
}

#[test]
fn expired_retry_advice_keeps_the_second_exponential_wait() {
    use super::retry::{AttemptFacts, FailurePoint, Jitter, RetryPolicy, retry_after};
    for advice in [
        retry_after("0"),
        retry_after("Tue, 14 Nov 2023 22:13:20 GMT"),
        Some(Duration::ZERO),
    ] {
        let wait = RetryPolicy::TURN.next_wait(
            AttemptFacts::default(),
            2,
            FailurePoint::Refused,
            advice,
            Duration::ZERO,
            Jitter::LONGEST,
        );
        assert_eq!(wait.delay(), Some(Duration::from_secs(2)));
    }
}

#[tokio::test]
async fn the_retry_matrix_holds_for_every_failure_point() {
    use ModelRetryDeclineReason::{Budget, ServerEffect as Effect};
    use Peer::*;
    use ReplaySafety::{CostOnly as Cost, ServerEffect};
    let replayed = &[(M, REPLAY), (M, None)];
    let kept = &[(M, None)];
    let rows = [
        // A provable refusal replays whatever the body may cost.
        row(
            "503 cost-only",
            &[Status(503)],
            Cost,
            &[(M, REFUSED), (M, None)],
            None,
        ),
        row(
            "503 server effect",
            &[Status(503)],
            ServerEffect,
            &[(M, REFUSED), (M, None)],
            None,
        ),
        row(
            "503 until the budget ends",
            &[Status(503); 4],
            Cost,
            &[(M, REFUSED), (M, REFUSED), (M, REFUSED), (M, None)],
            Some(Budget),
        ),
        // An ambiguous status replays only a cost-only body.
        row("500 cost-only", &[Status(500)], Cost, replayed, None),
        row(
            "500 server effect",
            &[Status(500)],
            ServerEffect,
            kept,
            Some(Effect),
        ),
        row("400 is never retried", &[Status(400)], Cost, kept, None),
        // Cut while the request was still being written: proven unsent.
        Row {
            body: BIG,
            ..row(
                "cut during request",
                &[CutDuringRequest],
                Cost,
                &[(I, UNSENT), (M, None)],
                None,
            )
        },
        Row {
            body: BIG,
            ..row(
                "cut during request, server effect",
                &[CutDuringRequest],
                ServerEffect,
                &[(I, UNSENT), (M, None)],
                None,
            )
        },
        // Before the head, after the whole request: may have transmitted.
        row(
            "reset before head",
            &[ResetBeforeHead],
            Cost,
            replayed,
            None,
        ),
        row(
            "reset before head, server effect",
            &[ResetBeforeHead],
            ServerEffect,
            kept,
            Some(Effect),
        ),
        row(
            "stall before head",
            &[StallBeforeHead],
            Cost,
            replayed,
            None,
        ),
        row(
            "stall before head, server effect",
            &[StallBeforeHead],
            ServerEffect,
            kept,
            Some(Effect),
        ),
        // After the head.
        row("cut after head", &[CutAfterHead], Cost, replayed, None),
        row(
            "cut after head, server effect",
            &[CutAfterHead],
            ServerEffect,
            kept,
            Some(Effect),
        ),
        // Mid-body: delivered output is discarded by the replay.
        Row {
            discarded: true,
            ..row("cut mid-body", &[CutMidBody], Cost, replayed, None)
        },
        row(
            "cut mid-body, server effect",
            &[CutMidBody],
            ServerEffect,
            kept,
            Some(Effect),
        ),
        Row {
            discarded: true,
            ..row("stall mid-body", &[StallMidBody], Cost, replayed, None)
        },
        row(
            "stall mid-body, server effect",
            &[StallMidBody],
            ServerEffect,
            kept,
            Some(Effect),
        ),
    ];
    for row in rows {
        let (origin, connections) = peer(row.script.to_vec()).await;
        let outcome = Case {
            body: row.body,
            ..Case::new(row.safety)
        }
        .run(origin)
        .await;
        let name = row.name;
        let sent: Vec<_> = outcome
            .sent
            .iter()
            .map(|sent| (sent.fact, sent.next))
            .collect();
        assert_eq!(sent, row.sent, "{name}: transmission facts");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            row.sent.len(),
            "{name}: physical attempts"
        );
        assert_eq!(
            outcome.dispatched, row.dispatched,
            "{name}: dispatched permits"
        );
        let retried = row.sent.len() - 1;
        assert_eq!(
            outcome.retries.len(),
            retried + usize::from(row.declined.is_some()),
            "{name}: retry notices"
        );
        assert_eq!(
            outcome
                .retries
                .last()
                .and_then(|retry| retry.loss().declined_reason),
            row.declined,
            "{name}: decline"
        );
        assert_eq!(
            outcome
                .retries
                .first()
                .is_some_and(plakous_model::ModelRetry::output_discarded),
            row.discarded,
            "{name}: discarded output"
        );
        let succeeded = row.sent.last().is_some_and(|(_, next)| next.is_none())
            && row.declined.is_none()
            && !matches!(row.script, [Status(400)]);
        assert_eq!(
            outcome.result.is_ok(),
            succeeded,
            "{name}: result {:?}",
            outcome.result.err()
        );
        if row.safety == ServerEffect && row.declined == Some(Effect) {
            assert_eq!(
                connections.load(Ordering::SeqCst),
                1,
                "{name}: replayed a server effect"
            );
        }
    }
}

/// A refused connect is proven unsent: it rides out the outage on its own
/// allowance, refunds every permit and replays even a server-effect body.
#[tokio::test]
async fn refused_connects_ride_out_and_refund_every_permit() {
    for safety in [ReplaySafety::CostOnly, ReplaySafety::ServerEffect] {
        let outcome = Case::new(safety).run(refusing().await).await;
        assert_eq!(outcome.sent.len(), 12, "{safety:?}");
        assert!(outcome.sent.iter().all(|sent| sent.fact == N));
        assert!(outcome.sent[..11].iter().all(|sent| sent.next == UNSENT));
        assert_eq!(outcome.sent[11].next, None);
        assert_eq!(outcome.dispatched, 0, "{safety:?}: refunds");
        assert_eq!(
            outcome
                .retries
                .last()
                .and_then(|retry| retry.loss().declined_reason),
            Some(ModelRetryDeclineReason::Budget)
        );
        assert_eq!(
            outcome.result.unwrap_err().kind(),
            ModelErrorKind::Transport
        );
    }
}

#[tokio::test]
async fn a_401_claims_exactly_one_refresh_and_one_redispatch() {
    struct Row {
        name: &'static str,
        script: &'static [Peer],
        safety: ReplaySafety,
        next_generation: Option<u64>,
        sent: &'static [(TransmissionFact, Option<ModelDispatchRetry>)],
        rejections: u32,
        ok: bool,
    }
    let rows = [
        Row {
            name: "rejected twice",
            script: &[Peer::Status(401), Peer::Status(401)],
            safety: ReplaySafety::CostOnly,
            next_generation: Some(2),
            sent: &[(M, REFUSED), (M, None)],
            rejections: 1,
            ok: false,
        },
        Row {
            name: "renewed",
            script: &[Peer::Status(401)],
            safety: ReplaySafety::CostOnly,
            next_generation: Some(2),
            sent: &[(M, REFUSED), (M, None)],
            rejections: 1,
            ok: true,
        },
        Row {
            name: "no newer generation",
            script: &[Peer::Status(401)],
            safety: ReplaySafety::CostOnly,
            next_generation: None,
            sent: &[(M, None)],
            rejections: 1,
            ok: false,
        },
        Row {
            name: "server effect",
            script: &[Peer::Status(401)],
            safety: ReplaySafety::ServerEffect,
            next_generation: Some(2),
            sent: &[(M, None)],
            rejections: 0,
            ok: false,
        },
    ];
    for row in rows {
        let name = row.name;
        let (origin, connections) = peer(row.script.to_vec()).await;
        let custodian = FakeCustodian::new(row.next_generation);
        let outcome = Case {
            custodian: Arc::clone(&custodian),
            ..Case::new(row.safety)
        }
        .run(origin)
        .await;
        let sent: Vec<_> = outcome
            .sent
            .iter()
            .map(|sent| (sent.fact, sent.next))
            .collect();
        assert_eq!(sent, row.sent, "{name}");
        assert_eq!(connections.load(Ordering::SeqCst), row.sent.len(), "{name}");
        assert_eq!(
            custodian.rejections(),
            row.rejections,
            "{name}: AfterRejection claims"
        );
        assert_eq!(
            outcome.dispatched,
            u32::try_from(row.sent.len()).unwrap(),
            "{name}"
        );
        assert!(
            outcome.retries.is_empty(),
            "{name}: a renewal is not a retry"
        );
        match outcome.result {
            Ok(_) => assert!(row.ok, "{name}"),
            Err(error) => {
                assert!(!row.ok, "{name}");
                assert_eq!(error.kind(), ModelErrorKind::Authentication, "{name}");
            }
        }
    }
}

/// A credential that moved or rotated during attempt 1 refuses attempt 2
/// unsent: the custodian revalidates the call's fence before every send.
/// Attempt 1 may have reached the provider, so the call's error never
/// claims the whole call was proven unsent.
#[tokio::test]
async fn a_moved_credential_refuses_the_retry_unsent() {
    for (name, rotated) in [
        ("new generation", facts(2, 7)),
        ("other account", facts(1, 9)),
    ] {
        let (origin, connections) = peer(vec![Peer::ResetBeforeHead]).await;
        let outcome = Case {
            custodian: FakeCustodian::rotating(None, Some(rotated)),
            ..Case::new(ReplaySafety::CostOnly)
        }
        .run(origin)
        .await;
        let sent: Vec<_> = outcome
            .sent
            .iter()
            .map(|sent| (sent.fact, sent.next))
            .collect();
        assert_eq!(sent, [(M, REPLAY), (N, None)], "{name}");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "{name}: attempt 2 was sent"
        );
        assert_eq!(outcome.dispatched, 1, "{name}");
        let error = outcome.result.unwrap_err();
        assert_eq!(error.kind(), ModelErrorKind::Authentication, "{name}");
        assert!(error.dispatch_rejection().is_none(), "{name}: {error:?}");
    }
}

#[tokio::test]
async fn a_426_version_gate_is_drift_and_never_retried() {
    for safety in [ReplaySafety::CostOnly, ReplaySafety::ServerEffect] {
        let (origin, connections) = peer(vec![Peer::Status(426); 4]).await;
        let custodian = FakeCustodian::new(Some(2));
        let outcome = Case {
            route: &SUPERGROK,
            custodian: Arc::clone(&custodian),
            ..Case::new(safety)
        }
        .run(origin)
        .await;
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.retries.len(), 0);
        assert_eq!(custodian.rejections(), 0);
        let error = outcome.result.unwrap_err();
        assert_eq!(error.kind(), ModelErrorKind::InvalidConfiguration);
        assert_eq!(
            error.message(),
            CompatibilityDrift::VersionGate.message("SuperGrok")
        );
    }
}

// ------------------------------------------------------------------ guard

#[tokio::test]
async fn only_proof_of_no_send_refunds_an_authorized_permit() {
    let gate = gate();
    let guard = guard(FakeCustodian::new(None), &gate);

    let mut unsent = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    unsent.fields().await.unwrap();
    assert_eq!(dispatched(&gate), 1);
    let _ = unsent.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 0);

    for fact in [
        TransmissionFact::RequestIncomplete,
        TransmissionFact::MayHaveTransmitted,
    ] {
        let mut sent = guard
            .admit(SubscriptionRequestClass::Inference, 10)
            .await
            .unwrap();
        sent.fields().await.unwrap();
        let _ = sent.settle(fact);
    }
    assert_eq!(dispatched(&gate), 2);

    // A permit never authorized is not dispatched, so there is nothing to refund.
    let idle = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    let _ = idle.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 2);
}

#[tokio::test]
async fn a_stalled_preflight_spends_the_head_deadline() {
    let err = preflight::<()>(
        &CancellationToken::new(),
        Instant::now() + Duration::from_millis(5),
        std::future::pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), ModelErrorKind::Timeout);
}

#[cfg(feature = "anthropic")]
#[test]
fn anthropic_credit_requires_the_typed_400_prefix() {
    use crate::routes::anthropic_api::credit_error;
    let headers = Headers::from_host(HeaderMap::new());
    let body = r#"{"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. More details."}}"#;
    let classify =
        |status, text: &str| credit_error("m", status, &headers, text.as_bytes()).map(|e| e.kind());
    assert_eq!(classify(400, body), Some(ModelErrorKind::QuotaExceeded));
    assert_eq!(classify(401, body), None);
    assert_eq!(classify(400, &body.replace("Your", "Quoted: Your")), None);
    assert_eq!(
        classify(400, &body.replace("invalid_request_error", "other")),
        None
    );
}

#[test]
fn feed_keeps_complete_frames_and_checks_strict_eof() {
    for bytes in [
        b"data: answer\n\ndata: \xff\n".as_slice(),
        b"data: answer\n\ndata: done\n",
    ] {
        let mut feed = Feed::new(&DispatchLimits::default(), "openrouter.responses.v1");
        let mut decoder = TestDecoder {
            done: false,
            progress: None,
        };
        let mut events = vec![];
        let result = feed
            .push(Some(bytes), &mut decoder, &mut events, |_| {})
            .and_then(|()| feed.push(None, &mut decoder, &mut events, |_| {}));
        assert!(matches!(result, Err(FeedError::Decode(_))));
        assert_eq!(events.len(), 1);
        assert!(!decoder.done);
    }
}

#[tokio::test]
async fn admission_binds_wire_identity_and_exact_expiry() {
    use plakous_model::{FixedClock, Timestamp};
    let custodian = FakeCustodian::new(None);
    let before = Timestamp::new(100, 8).unwrap();
    let expiry = Timestamp::new(100, 9).unwrap();
    let guard = guard(custodian.clone(), &gate())
        .bind(facts(1, 7))
        .until(Arc::new(FixedClock::new(before)), expiry);
    let class = SubscriptionRequestClass::Inference;
    let first = guard.admit(class, 1).await.unwrap();
    let settled = first.settle(TransmissionFact::NotStarted);
    let expired = guard
        .clone()
        .until(Arc::new(FixedClock::new(expiry)), expiry);
    assert!(matches!(
        expired.readmit(&settled, class, 1),
        Err(GuardError::NotReady)
    ));
    custodian
        .facts
        .lock()
        .unwrap()
        .wire_identity
        .insert("user".into(), "changed".into());
    assert!(matches!(
        guard.admit(class, 1).await,
        Err(GuardError::Custody(CustodyError::AccountChanged))
    ));
}

#[tokio::test]
async fn a_readmitted_attempt_keeps_the_calls_fence() {
    let gate = gate();
    let custodian = FakeCustodian::new(None);
    let guard = guard(Arc::clone(&custodian), &gate);
    let mut first = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    first.fields().await.unwrap();
    let settled = first.settle(TransmissionFact::MayHaveTransmitted);

    let mut same = guard
        .readmit(&settled, SubscriptionRequestClass::Inference, 10)
        .unwrap();
    assert_eq!(same.fence(), settled.fence());
    same.fields().await.unwrap();
    let settled = same.settle(TransmissionFact::MayHaveTransmitted);

    *custodian.facts.lock().unwrap() = facts(3, 7);
    let mut moved = guard
        .readmit(&settled, SubscriptionRequestClass::Inference, 10)
        .unwrap();
    assert_eq!(moved.fence().generation.get(), 1);
    assert!(matches!(
        moved.fields().await,
        Err(GuardError::Custody(CustodyError::FenceMoved { .. }))
    ));
    let _ = moved.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 2);
}

#[tokio::test]
async fn a_rejected_fence_gets_exactly_one_refresh_per_call() {
    let gate = gate();
    let custodian = FakeCustodian::new(Some(2));
    let template = guard(Arc::clone(&custodian), &gate);
    let mut guard = template.for_call();

    let mut first = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    first.fields().await.unwrap();
    let rejected = first.settle(TransmissionFact::MayHaveTransmitted);

    let mut second = guard
        .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    assert_eq!(second.fence().generation.get(), 2);
    second.fields().await.unwrap();
    let rejected = second.settle(TransmissionFact::MayHaveTransmitted);

    assert!(matches!(
        guard
            .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
            .await,
        Err(GuardError::AlreadyRefreshed)
    ));
    assert_eq!(custodian.rejections(), 1);

    // The next logical call claims its own refresh.
    let next_call = template
        .for_call()
        .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
        .await;
    assert!(!matches!(next_call, Err(GuardError::AlreadyRefreshed)));
    assert_eq!(custodian.rejections(), 2);
}

#[tokio::test]
async fn a_refresh_that_keeps_the_rejected_generation_refuses_unsent() {
    let gate = gate();
    let mut guard = guard(FakeCustodian::new(None), &gate);
    let mut first = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    first.fields().await.unwrap();
    let rejected = first.settle(TransmissionFact::MayHaveTransmitted);
    assert!(matches!(
        guard
            .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
            .await,
        Err(GuardError::StillRejected)
    ));
    assert_eq!(dispatched(&gate), 1);
}

#[tokio::test]
async fn fields_refuse_once_the_fence_moved_and_send_nothing() {
    let gate = gate();
    let custodian = FakeCustodian::new(None);
    let guard = guard(Arc::clone(&custodian), &gate);
    let mut admitted = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    *custodian.facts.lock().unwrap() = facts(5, 7);
    assert!(matches!(
        admitted.fields().await,
        Err(GuardError::Custody(CustodyError::FenceMoved { .. }))
    ));
    let _ = admitted.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 0);
}

// ------------------------------------------------------------------ retry

#[test]
fn only_transport_proof_is_proven_unsent() {
    use crate::transport::{ErrorKind, Phase};
    for phase in [Phase::Resolution, Phase::Connect, Phase::Tls] {
        let failure = Failure::for_test(phase, N, ErrorKind::Io);
        let retry = RetryFailure::transport(failure).unwrap();
        assert_eq!(retry.dispatch_retry(), ModelDispatchRetry::ProvenUnsent);
    }
    // Not started, but past connection setup: not proof.
    let write = Failure::for_test(Phase::RequestWrite, N, ErrorKind::Io);
    assert_eq!(retry::TransportRejection::from_failure(write), None);
    assert_eq!(
        RetryFailure::transport(write).unwrap().dispatch_retry(),
        ModelDispatchRetry::PolicyReplay
    );
    let incomplete = Failure::for_test(Phase::RequestWrite, I, ErrorKind::Io);
    assert_eq!(
        RetryFailure::transport(incomplete)
            .unwrap()
            .dispatch_retry(),
        ModelDispatchRetry::ProvenUnsent
    );
    for phase in [Phase::Connect, Phase::ResponseHead, Phase::ResponseBody] {
        let ambiguous = Failure::for_test(phase, M, ErrorKind::Io);
        assert_eq!(retry::TransportRejection::from_failure(ambiguous), None);
        assert_eq!(
            RetryFailure::transport(ambiguous).unwrap().dispatch_retry(),
            ModelDispatchRetry::PolicyReplay
        );
    }
    // Local limits are never transient.
    let internal = Failure::for_test(Phase::ResponseHead, M, ErrorKind::Internal);
    assert!(RetryFailure::transport(internal).is_none());
}

/// A Codex 401 wrapping an upstream overload spends the 503 budget and
/// never claims a refresh; a route that has not opted in keeps the 401.
#[tokio::test]
async fn a_wrapped_overload_retries_as_a_503_without_a_refresh() {
    let (origin, connections) = peer(vec![Peer::WrappedOverload]).await;
    let custodian = FakeCustodian::new(Some(2));
    let outcome = Case {
        route: &WRAPPED,
        custodian: Arc::clone(&custodian),
        ..Case::new(ReplaySafety::CostOnly)
    }
    .run(origin)
    .await;
    assert!(outcome.result.is_ok(), "{:?}", outcome.result.err());
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.retries.len(), 1);
    assert_eq!(custodian.rejections(), 0);

    let (origin, connections) = peer(vec![Peer::WrappedOverload]).await;
    let custodian = FakeCustodian::new(None);
    let outcome = Case {
        custodian: Arc::clone(&custodian),
        ..Case::new(ReplaySafety::CostOnly)
    }
    .run(origin)
    .await;
    assert_eq!(
        outcome.result.unwrap_err().kind(),
        ModelErrorKind::Authentication
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.retries.len(), 0);
    assert_eq!(custodian.rejections(), 1);
}

/// A 200 that is not an event stream fails once as a protocol error. A head
/// with no media type is the stream only on a route whose upstream omits it,
/// and such a route still refuses another media type.
#[tokio::test]
async fn a_200_that_is_not_an_event_stream_is_never_replayed() {
    for (route, script, streams) in [
        (&PLAIN, Peer::JsonOk, false),
        (&PLAIN, Peer::UntypedOk, false),
        (&UNTYPED, Peer::JsonOk, false),
        (&UNTYPED, Peer::UntypedOk, true),
    ] {
        let (origin, connections) = peer(vec![script; 4]).await;
        let outcome = Case {
            route,
            ..Case::new(ReplaySafety::CostOnly)
        }
        .run(origin)
        .await;
        match outcome.result {
            Ok(_) => assert!(streams, "an untyped head streamed on a typed route"),
            Err(error) => {
                assert!(!streams, "{error:?}");
                assert_eq!(error.kind(), ModelErrorKind::Protocol);
            }
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.retries.len(), 0);
    }
}

/// An in-band server error replays before answer output and never after;
/// a Chat upstream deadline replays at most once.
#[tokio::test]
async fn in_band_errors_replay_by_their_rule() {
    let reasoning_only = Peer::Sse("data: delta\n\ndata: server_error\n\n");
    let (origin, connections) = peer(vec![reasoning_only]).await;
    let outcome = Case::new(ReplaySafety::CostOnly).run(origin).await;
    assert!(outcome.result.is_ok(), "{:?}", outcome.result.err());
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.retries.len(), 1);

    let answered = Peer::Sse("data: answer\n\ndata: server_error\n\n");
    let (origin, connections) = peer(vec![answered]).await;
    let outcome = Case::new(ReplaySafety::CostOnly).run(origin).await;
    assert_eq!(
        outcome.result.unwrap_err().kind(),
        ModelErrorKind::Unavailable
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.retries.len(), 0);

    let deadline = Peer::Sse("data: deadline\n\n");
    let (origin, connections) = peer(vec![deadline, deadline]).await;
    let outcome = Case::new(ReplaySafety::CostOnly).run(origin).await;
    assert_eq!(outcome.result.unwrap_err().kind(), ModelErrorKind::Timeout);
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.retries.len(), 1);
}

/// xAI's 403 usage-guideline refusal is a policy refusal on both xAI routes;
/// another 403 code, or the same body on another route, stays Authorization.
#[test]
fn an_xai_usage_refusal_is_policy_only_on_the_xai_routes() {
    let refusal =
        br#"{"code":"permission-denied","error":"I'm sorry, I can't help with that request."}"#;
    let blocked = br#"{"code":"permission-denied:team-blocked","error":"blocked"}"#;
    let kind = |spec: &'static RouteSpec, body: &[u8]| {
        errors::route_error(spec, "m", 403, &Headers::from_host(HeaderMap::new()), body)
            .unwrap_or_else(|| {
                errors::status_error(crate::codec::for_api(spec.compat.api()).unwrap(), 403, body)
            })
            .kind()
    };
    for spec in [
        &crate::routes::xai_api::SPEC,
        &crate::routes::supergrok_oauth::SPEC,
    ] {
        assert_eq!(
            kind(spec, refusal),
            ModelErrorKind::Policy,
            "{}",
            spec.route
        );
        assert_eq!(
            kind(spec, blocked),
            ModelErrorKind::Authorization,
            "{}",
            spec.route
        );
    }
    assert_eq!(
        kind(&crate::routes::openai_api::OPENAI_API, refusal),
        ModelErrorKind::Authorization
    );
}

/// A stream that keeps sending keepalives but no output after its answer
/// started is cut at the stall bound, with an error that names what
/// stalled and for how long; a cost-only request replays it.
#[tokio::test]
async fn a_stalled_answer_is_cut_despite_keepalives() {
    let stalled = Peer::Keepalives("data: answer\n\n");
    let case = |safety| Case {
        stall: Duration::from_millis(600),
        ..Case::new(safety)
    };
    let (origin, connections) = peer(vec![stalled]).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        case(ReplaySafety::ServerEffect).run(origin),
    )
    .await
    .expect("the stall bound ends the stream");
    let error = outcome.result.unwrap_err();
    assert_eq!(error.kind(), ModelErrorKind::Timeout);
    assert!(
        error
            .message()
            .contains("stalled in the answer: no event for "),
        "{}",
        error.message()
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    let last = outcome.activity.last().unwrap();
    assert!(last.keepalive_count > 0 && last.semantic_gap_ms >= 600);

    let (origin, connections) = peer(vec![stalled]).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        case(ReplaySafety::CostOnly).run(origin),
    )
    .await
    .expect("the stall bound ends the stream");
    assert!(outcome.result.is_ok(), "{:?}", outcome.result.err());
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        outcome.retries[0].cause(),
        plakous_model::ModelRetryCause::StreamInterrupted {
            fault: ModelTransportFault::Timeout
        }
    );
}

/// Tool input the codec does not project still reports that output
/// started, so first output is stamped with no content event.
#[tokio::test]
async fn suppressed_tool_input_reports_output_started() {
    let (origin, _) = peer(vec![Peer::Sse("data: tool\n\ndata: done\n\n")]).await;
    let outcome = Case::new(ReplaySafety::CostOnly).run(origin).await;
    assert!(outcome.result.is_ok(), "{:?}", outcome.result.err());
    assert!(outcome.output_before_content);
}
