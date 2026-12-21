//! The one attempt loop every route dispatches through.
//!
//! [`run`] sends a route's sealed bytes. The [`DispatchGuard`] admits the
//! first physical attempt (permit, fresh facts, due refresh, fence) and
//! readmits every later one at that same fence, which the custodian
//! revalidates in [`Admitted::fields`] just before the send. The route
//! transport sends, [`retry`] classifies the outcome and the codec's decoder
//! reads the stream. Wire grammar stays in the codec.

mod activity;
pub mod errors;
mod guard;
pub mod lookup;
#[cfg(test)]
mod lookup_tests;
pub mod retry;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_channel::mpsc;
use futures_util::future::{Either, select};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use plakous_model::subscription_limit::SubscriptionRequestClass;
use plakous_model::{
    CancellationToken, Digest, ModelCallContext, ModelDispatchRejectionClass as Rejection,
    ModelDispatchRetry, ModelError, ModelErrorContext, ModelErrorKind, ModelErrorPhase, ModelEvent,
    ModelHttpStatus, ModelId, ModelRetryDeclineReason, ModelRetryLoss, ModelRetryRisk,
    ModelRetryability, ModelStream, ModelTransportFault, ProtocolId, RouteId, StartModelCall,
    Timestamp,
};

use activity::Activity;
#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
pub(crate) use guard::CatalogLogin;
pub use guard::{Admitted, DispatchGuard, GuardError, Settled};
use retry::{AttemptFacts, Jitter, ReplaySafety, RetryBudget, RetryFailure, RetryWindow};

use crate::auth::custody::{CredentialFields, pinned};
use crate::codec::{
    DecodeCx, DecodeError, DecoderFactory, InBand, Lowered, Progress, StreamDecoder, WireCodec,
};
use crate::registry::{HeaderList, RouteSpec};
use crate::transport::{
    Bytes, CancellationToken as HttpCancellation, ErrorKind, ExchangeControl, Failure, HeaderMap,
    HeaderName, HeaderValue, Headers, Limits, Method, Origin, Request, RouteTransport,
    SensitiveBytes, SseDecoder, SseLimits, TransmissionFact, retry_disabled,
    sensitive_header_value,
};

#[cfg(target_arch = "wasm32")]
pub(crate) use plakous_model::local_runtime::{Instant, sleep};
// Tokio's clock, so deadlines agree with the transport's own timers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use tokio::time::{Instant, sleep};

/// The most of an error body read for classification.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Per-attempt transport bounds. A codec may impose tighter decoding limits.
#[derive(Clone, Copy)]
pub struct DispatchLimits {
    pub head_timeout: Duration,
    pub channel_capacity: usize,
    pub sse: SseLimits,
    pub max_bytes: usize,
    pub max_events: usize,
    /// Silence between semantic events, keepalives aside, after which a
    /// stream streaming answer output has stalled.
    pub stall: Duration,
}

impl Default for DispatchLimits {
    fn default() -> Self {
        Self {
            head_timeout: Duration::from_secs(120),
            channel_capacity: 32,
            sse: SseLimits::default(),
            max_bytes: usize::MAX,
            max_events: usize::MAX,
            stall: Duration::from_secs(300),
        }
    }
}

/// Everything one logical call dispatches with.
pub struct Dispatch {
    /// The route.
    pub spec: &'static RouteSpec,
    pub limits: DispatchLimits,
    /// The route's codec.
    pub codec: &'static dyn WireCodec,
    /// The sealed request: never rebuilt between physical attempts.
    pub lowered: Arc<Lowered>,
    /// Non-secret route headers, already added by the route's hook.
    pub headers: HeaderList,
    /// This call's guard.
    pub guard: DispatchGuard,
    /// Direct or through a credential gateway.
    pub transport: RouteTransport,
    /// The request class the call is metered as.
    pub class: SubscriptionRequestClass,
    /// The wire model id the request names.
    pub model: String,
    /// The account binding replay envelopes are scoped to.
    pub account: Option<Digest>,
    /// Call-bound decoder factory from [`WireCodec::prepare`].
    pub decoder: DecoderFactory,
    /// Non-secret serialized decoder state persisted in a v3 relay journal
    /// locator so [`recover`] can decode the stream after a restart.
    pub recovery_decoder: Option<String>,
    /// Optional dynamic `(origin, path)` override for routes without fixed URLs.
    pub endpoint: Option<(String, String)>,
}

/// Runs one logical call: the attempt loop over `dispatch`. The request URL
/// is the row's exact origin and path (or dynamic endpoint), and only a pinned
/// URL is sent when the route defines pins.
pub fn run(dispatch: Dispatch, call: ModelCallContext) -> StartModelCall {
    Box::pin(async move {
        let spec = dispatch.spec;
        let (origin_str, path_str) = match &dispatch.endpoint {
            Some((origin, path)) => (origin.as_str(), path.as_str()),
            None => (spec.origin, spec.path),
        };
        let origin_trimmed = origin_str.trim_end_matches('/');
        let pinned =
            spec.pins.is_empty() || pinned(spec.pins, "POST", origin_trimmed, path_str).is_some();
        // An operator's compatible endpoint may be plain HTTP to a private
        // address literal; every fixed row is HTTPS.
        let origin = match origin_str.strip_prefix("http://") {
            Some(authority) => Origin::private_http_authority(authority),
            None => Origin::parse(origin_str),
        };
        let origin = origin.ok().filter(|_| pinned).ok_or_else(|| {
            errors::unsent(
                ModelErrorKind::InvalidConfiguration,
                Rejection::Binding,
                "the route's inference URL is not configured and pinned",
            )
        })?;
        let upstream = upstream(&dispatch.transport)?;
        if call.cancellation().is_cancelled() {
            return Err(ModelError::cancelled());
        }
        let (stream, _) = start(dispatch, call, upstream, origin, real_sleep).await?;
        Ok(stream)
    })
}

/// How the loop waits between attempts; tests pass one that returns at once.
pub(crate) type Sleep = fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;

fn real_sleep(delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(sleep(delay))
}

/// One settled physical attempt: what may have reached the peer, and the
/// authority granted for the next attempt when one followed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Sent {
    pub fact: TransmissionFact,
    pub next: Option<ModelDispatchRetry>,
}

type Log = Arc<Mutex<Vec<Sent>>>;
type Events = mpsc::Sender<Result<ModelEvent, ModelError>>;

/// Admits the first attempt and returns the stream that drives the rest,
/// with the log of settled attempts.
pub(crate) async fn start(
    dispatch: Dispatch,
    call: ModelCallContext,
    upstream: Client,
    origin: Origin,
    sleep: Sleep,
) -> Result<(ModelStream, Log), ModelError> {
    let started = Instant::now();
    let log = Log::default();
    let (events, receiver) = mpsc::channel(dispatch.limits.channel_capacity);
    let timeout = dispatch.limits.head_timeout;
    let call = Call {
        hard: call.deadline().and_then(deadline_instant),
        timeout: call
            .dispatch_timeout()
            .map_or(timeout, |budget| budget.min(timeout)),
        body: Bytes::from(dispatch.lowered.body.clone()),
        context: call,
        upstream,
        origin,
        sleep,
        log: Arc::clone(&log),
        deadline_replayed: AtomicBool::new(false),
    };
    let admitted = preflight(
        call.cancellation(),
        call.head_deadline(started),
        dispatch
            .guard
            .admit(dispatch.class, input_tokens(&dispatch.lowered)),
    )
    .await?;
    let driver = drive(dispatch, call, admitted, events, started)
        .into_stream()
        .filter_map(|()| std::future::ready(None));
    Ok((
        Box::pin(futures_util::stream::select(receiver, driver)),
        log,
    ))
}

struct Call {
    context: ModelCallContext,
    upstream: Client,
    origin: Origin,
    sleep: Sleep,
    hard: Option<Instant>,
    timeout: Duration,
    body: Bytes,
    log: Log,
    /// A Chat in-band upstream deadline was already replayed once.
    deadline_replayed: AtomicBool,
}

impl Call {
    fn head_deadline(&self, started: Instant) -> Instant {
        let deadline = started.checked_add(self.timeout).unwrap_or(started);
        self.hard.map_or(deadline, |hard| hard.min(deadline))
    }

    fn cancellation(&self) -> &CancellationToken {
        self.context.cancellation()
    }
}

enum End {
    /// The terminal response was delivered.
    Done,
    /// The call ends with this error.
    Fail(ModelError),
    /// The retry policy decides; the error ends the call if it declines.
    Retry(ModelError, RetryFailure),
    /// HTTP 401 the call may renew once.
    Unauthorized(ModelError),
}

pub(crate) async fn preflight<T>(
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Result<T, GuardError>>,
) -> Result<T, ModelError> {
    let timeout = || {
        errors::unsent(
            ModelErrorKind::Timeout,
            Rejection::Unavailable,
            "credential admission timed out",
        )
    };
    if cancel.is_cancelled() {
        return Err(ModelError::cancelled());
    }
    if deadline <= Instant::now() {
        return Err(timeout());
    }
    tokio::select! {
        biased;
        () = cancel.clone().cancelled() => Err(ModelError::cancelled()),
        () = sleep(deadline.saturating_duration_since(Instant::now())) => Err(timeout()),
        result = work => result.map_err(|error| errors::guard_error(&error)),
    }
}

async fn drive(
    mut dispatch: Dispatch,
    call: Call,
    first: Admitted,
    mut events: Events,
    mut started: Instant,
) {
    let tokens = input_tokens(&dispatch.lowered);
    let turn_rooted = call.context.ordinary_round();
    let mut facts = AttemptFacts {
        replay_safety: dispatch.lowered.replay_safety,
        ..AttemptFacts::default()
    };
    let mut budget = RetryBudget::default();
    let mut admitted = first;
    let mut activity = Activity::default();
    loop {
        let (sent, end) = attempt(
            &dispatch,
            &call,
            call.head_deadline(started),
            &mut admitted,
            &mut facts,
            &mut activity,
            &mut events,
        )
        .await;
        let settled = admitted.settle(sent);
        let (error, next) = match end {
            End::Done => (None, None),
            End::Fail(error) => (Some(error), None),
            // A 401 renews once, and only a body whose replay costs nothing more.
            End::Unauthorized(error) => {
                let renewed = if turn_rooted
                    && facts.replay_safety == ReplaySafety::CostOnly
                    && budget.permits_renewal(facts)
                {
                    let guard = &mut dispatch.guard;
                    started = Instant::now();
                    Some(
                        preflight(
                            call.cancellation(),
                            call.head_deadline(started),
                            guard.on_unauthorized(&settled, dispatch.class, tokens),
                        )
                        .await,
                    )
                } else {
                    None
                };
                match renewed {
                    Some(Ok(next)) => (Some(error), Some((ModelDispatchRetry::Refused, next))),
                    Some(Err(e))
                        if matches!(
                            e.kind(),
                            ModelErrorKind::Cancelled | ModelErrorKind::Timeout
                        ) =>
                    {
                        (Some(e), None)
                    }
                    _ => (Some(error), None),
                }
            }
            End::Retry(error, failure) => {
                let next = failure.dispatch_retry();
                let window = RetryWindow {
                    remaining: call
                        .hard
                        .map(|hard| hard.saturating_duration_since(Instant::now())),
                    elapsed: started.elapsed(),
                    turn_rooted,
                };
                let notice = budget.evaluate(&mut facts, window, failure, Jitter::random());
                let (declined, delay) = (notice.loss().declined_reason.is_some(), notice.delay());
                if events.send(Ok(ModelEvent::Retry(notice))).await.is_err() || declined {
                    (Some(error), None)
                } else if let Either::Right(_) =
                    select((call.sleep)(delay), call.cancellation().cancelled()).await
                {
                    (Some(ModelError::cancelled()), None)
                } else {
                    started = Instant::now();
                    match dispatch.guard.readmit(&settled, dispatch.class, tokens) {
                        Ok(admitted) => (Some(error), Some((next, admitted))),
                        Err(refusal) => (Some(errors::guard_error(&refusal)), None),
                    }
                }
            }
        };
        let retry = next.as_ref().map(|(retry, _)| *retry);
        if let Ok(mut log) = call.log.lock() {
            log.push(Sent {
                fact: sent,
                next: retry,
            });
        }
        let Some((retry, next)) = next else {
            if let Some(mut error) = error {
                // A refused later attempt proves only itself unsent: an
                // earlier one may have reached the provider.
                if error.dispatch_rejection().is_some() && call_may_have_transmitted(&call.log) {
                    error = ModelError::new(error.kind(), error.message().to_owned());
                }
                if error.kind() == ModelErrorKind::Cancelled && sent != TransmissionFact::NotStarted
                {
                    dispatch.attach_context(&mut error, None);
                }
                let _ = events.send(Err(error)).await;
            }
            return;
        };
        if let Some(fence) = call.context.dispatch_fence() {
            fence.permit_retry(retry);
        }
        admitted = next;
    }
}

fn call_may_have_transmitted(log: &Log) -> bool {
    log.lock().map_or(true, |log| {
        log.iter().any(|sent| {
            matches!(
                sent.fact,
                TransmissionFact::MayHaveTransmitted | TransmissionFact::RequestIncomplete
            )
        })
    })
}

/// One physical attempt: fields at the fence, send, then the error body or
/// the stream.
async fn attempt(
    dispatch: &Dispatch,
    call: &Call,
    head_deadline: Instant,
    admitted: &mut Admitted,
    facts: &mut AttemptFacts,
    activity: &mut Activity,
    events: &mut Events,
) -> (TransmissionFact, End) {
    let unsent = |error| (TransmissionFact::NotStarted, End::Fail(error));
    let mut fields = match preflight(call.cancellation(), head_deadline, admitted.fields()).await {
        Ok(fields) => fields,
        Err(error) => return unsent(error),
    };
    let hold = fields.take_hold();
    let Some(request) = request(dispatch, call, fields) else {
        let message = "the request could not be framed";
        return unsent(errors::unsent(
            ModelErrorKind::InvalidRequest,
            Rejection::Binding,
            message,
        ));
    };
    facts.physical = facts.physical.saturating_add(1);
    activity.restart(Instant::now());
    let http = HttpCancellation::new();
    #[cfg(not(target_arch = "wasm32"))]
    let (head_deadline, body_deadline) =
        (head_deadline.into_std(), call.hard.map(Instant::into_std));
    #[cfg(target_arch = "wasm32")]
    let body_deadline = call.hard;
    let control =
        ExchangeControl::streaming(head_deadline, http.clone()).with_body_deadline(body_deadline);
    #[cfg(feature = "gateway-client")]
    let control = {
        let mut control = control
            .with_exact_fence()
            .with_dispatch_parking(call.context.dispatch_parking().cloned());
        // Only a fenced ordinary round can be recovered, so only it spends
        // the gateway's per-caller journal quota.
        if call.context.ordinary_round()
            && let Some(fence) = call.context.dispatch_fence()
        {
            let fence = match &dispatch.recovery_decoder {
                Some(decoder) => fence.with_decoder(decoder.clone()),
                None => fence.clone(),
            };
            control = control
                .with_resumable_relay()
                .with_dispatch_fence(Some(fence));
        }
        control
    };
    let head = joined(
        send(&call.upstream, request, control),
        call.cancellation(),
        &http,
    )
    .await;
    drop(hold);
    let head = match head {
        Ok(head) => head,
        Err(failure) => {
            let error = errors::transport_error(failure);
            let end = match RetryFailure::transport(failure) {
                Some(retry) if failure.kind() != ErrorKind::Cancelled => End::Retry(error, retry),
                _ => End::Fail(error),
            };
            return (failure.transmission(), end);
        }
    };
    let untyped = dispatch.spec.hooks.untyped_stream;
    let end = if head.status.is_success() && !is_event_stream(&head.headers, untyped) {
        // Replaying cannot turn another body into a stream.
        let _ = head.body.close().await;
        let mut error = ModelError::new(
            ModelErrorKind::Protocol,
            "the provider answered without an event stream",
        );
        dispatch.attach_context(&mut error, Some(head.status.as_u16()));
        End::Fail(error)
    } else if head.status.is_success() {
        let request_id = response_request_id(&head.headers);
        // Retry-disabled advice on an accepted head also covers the stream.
        let disabled = retry_disabled(&head.headers);
        let end = stream(
            dispatch, call, head.body, request_id, &http, activity, events,
        )
        .await;
        if !matches!(end, End::Done)
            && let Some(activity) = activity.emit(Instant::now(), true)
        {
            let _ = events.send(Ok(ModelEvent::StreamActivity(activity))).await;
        }
        match end {
            End::Retry(error, failure) if disabled => End::Retry(
                error,
                failure.with_decline(ModelRetryDeclineReason::RetryDisabled),
            ),
            end => end,
        }
    } else {
        error_response(dispatch, call, head, &http).await
    };
    (TransmissionFact::MayHaveTransmitted, end)
}

/// The sealed body at the route's exact path, its headers, and the
/// credential fields as sensitive header values.
fn request(dispatch: &Dispatch, call: &Call, fields: CredentialFields) -> Option<Request> {
    let spec = dispatch.spec;
    if !spec.pins.is_empty() {
        let (origin, path) = dispatch
            .endpoint
            .as_ref()
            .map_or((spec.origin, spec.path), |(origin, path)| {
                (origin.as_str(), path.as_str())
            });
        let pin = pinned(spec.pins, "POST", origin.trim_end_matches('/'), path)?;
        if !crate::registry::pins::matches_fields(pin, &fields) {
            return None;
        }
    }
    let mut headers = HeaderMap::new();
    let has_content_type = dispatch
        .headers
        .iter()
        .any(|(name, _)| name.as_str() == "content-type");
    let has_accept = dispatch
        .headers
        .iter()
        .any(|(name, _)| name.as_str() == "accept");
    if !has_content_type {
        headers.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
    }
    if !has_accept {
        headers.insert(
            HeaderName::from_static("accept"),
            HeaderValue::from_static("text/event-stream"),
        );
    }
    let mut cred_pairs = Vec::with_capacity(fields.len());
    for (name, field) in fields {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let value = sensitive_header_value(SensitiveBytes::new(field.into_header_bytes())).ok()?;
        cred_pairs.push((name, value));
    }
    let cred_pos = dispatch
        .headers
        .credentials_position()
        .unwrap_or(dispatch.headers.len());
    let mut inserted_creds = false;
    for (idx, (name, value)) in dispatch.headers.iter().enumerate() {
        if idx == cred_pos {
            for (cn, cv) in cred_pairs.drain(..) {
                headers.append(cn, cv);
            }
            inserted_creds = true;
        }
        headers.append(name.clone(), value.clone());
    }
    if !inserted_creds {
        for (cn, cv) in cred_pairs {
            headers.append(cn, cv);
        }
    }
    let limits = Limits::for_streaming_inference();
    let body = call.body.clone();
    let path = dispatch
        .endpoint
        .as_ref()
        .map_or(dispatch.spec.path, |(_, path)| path.as_str());
    Request::new(
        call.origin.clone(),
        Method::POST,
        path,
        headers,
        body,
        &limits,
    )
    .ok()
}

impl Dispatch {
    fn attach_context(&self, error: &mut ModelError, status: Option<u16>) {
        attach_route_context(self.spec, &self.model, error, status);
    }
}

fn attach_route_context(
    spec: &'static RouteSpec,
    model: &str,
    error: &mut ModelError,
    status: Option<u16>,
) {
    let (Ok(protocol), Ok(route), Ok(model)) = (
        ProtocolId::new(spec.protocol),
        RouteId::new(spec.route),
        ModelId::new(model),
    ) else {
        return;
    };
    let phase = if status.is_some() {
        ModelErrorPhase::FirstEvent
    } else {
        ModelErrorPhase::Operation
    };
    let retry = match error.kind() {
        ModelErrorKind::Authentication | ModelErrorKind::QuotaExceeded => {
            ModelRetryability::Permanent
        }
        _ => ModelRetryability::Unsafe {
            risk: ModelRetryRisk::DuplicateInferenceOrBilling,
        },
    };
    if let Ok(mut context) = ModelErrorContext::new(protocol, route, model, phase, retry) {
        if let Some(status) = status.and_then(|s| ModelHttpStatus::new(s).ok()) {
            context = context.with_http_status(status);
        }
        let _ = error.attach_context(context);
    }
}

/// Recovers one relayed ordinary round from the gateway's v3 journal without
/// reserving or sending another upstream request.
#[cfg(feature = "gateway-client")]
#[allow(
    clippy::too_many_arguments,
    reason = "recovery rebinds the route's immutable metadata without cloning Dispatch"
)]
pub(crate) async fn recover(
    spec: &'static RouteSpec,
    limits: DispatchLimits,
    codec: &'static dyn WireCodec,
    transport: &RouteTransport,
    descriptor: &plakous_model::ResolvedModelDescriptor,
    model: &str,
    account: Option<Digest>,
    prepared: &plakous_model::PreparedCallRecord,
    locator: &plakous_model::ModelJournalLocator,
    cancellation: CancellationToken,
) -> plakous_model::ModelJournalRecovery {
    use crate::transport::relay::{Cancelled, RelayTransmission};
    use plakous_model::ModelJournalRecovery;

    let Some(relay) = transport.gateway() else {
        return ModelJournalRecovery::Unknown;
    };
    let round = prepared.round_record();
    if descriptor.route() != round.route() || descriptor.protocol() != round.dialect() {
        return ModelJournalRecovery::Unknown;
    }
    let Ok(transmission) = serde_json::from_str::<RelayTransmission>(&locator.reference) else {
        return ModelJournalRecovery::Unknown;
    };
    if transmission.deadline_unix_ms != locator.deadline_unix_ms {
        return ModelJournalRecovery::Unknown;
    }
    // Every codec's journal state names the account it was lowered for,
    // so a model bound to another account recovers nothing.
    let dcx = DecodeCx {
        compat: &spec.compat,
        protocol: spec.protocol,
        model,
        account,
        output_limit: round.output_limit(),
    };
    if codec
        .recover(&locator.decoder, &dcx, descriptor, None)
        .is_none()
    {
        return ModelJournalRecovery::Unknown;
    }
    let http_limits = Limits::for_streaming_inference();
    let http = HttpCancellation::new();
    #[cfg(not(target_arch = "wasm32"))]
    let deadline = (Instant::now() + Duration::from_secs(20 * 60)).into_std();
    #[cfg(target_arch = "wasm32")]
    let deadline = Instant::now() + Duration::from_secs(20 * 60);
    let control = ExchangeControl::with_cancellation(deadline, http.clone());
    let mut response = match Box::pin(joined(
        relay.attach_transmission(&transmission, &http_limits, control.clone()),
        &cancellation,
        &http,
    ))
    .await
    {
        Ok(response) => response,
        Err(error) if error.cause() == Some("gateway_attach_refused") => {
            return match Box::pin(joined(
                relay.cancel_transmission(&transmission, &http_limits, control),
                &cancellation,
                &http,
            ))
            .await
            {
                Some(Cancelled::NotStarted) => ModelJournalRecovery::Unclaimed,
                _ => ModelJournalRecovery::Unknown,
            };
        }
        Err(_) => return ModelJournalRecovery::Unknown,
    };
    let status = response.status();
    let headers = Headers::from_host(response.headers().clone());
    if !status.is_success() {
        let mut bytes = Vec::new();
        while bytes.len() < MAX_ERROR_BODY && !cancellation.is_cancelled() {
            match joined(response.next_data(), &cancellation, &http).await {
                Some(Ok(chunk)) => {
                    bytes
                        .extend_from_slice(&chunk[..chunk.len().min(MAX_ERROR_BODY - bytes.len())]);
                }
                Some(Err(_)) => {
                    response.close().await;
                    return ModelJournalRecovery::Unknown;
                }
                None => break,
            }
        }
        response.close().await;
        if cancellation.is_cancelled() {
            return ModelJournalRecovery::Unknown;
        }
        let code = status.as_u16();
        let mut error = errors::route_error(spec, model, code, &headers, &bytes)
            .unwrap_or_else(|| errors::status_error(codec, code, &bytes));
        attach_route_context(spec, model, &mut error, Some(code));
        return ModelJournalRecovery::Failure(Box::new(error), None);
    }
    let request_id = response_request_id(&headers);
    let Some(mut decoder) = codec.recover(&locator.decoder, &dcx, descriptor, request_id) else {
        response.close().await;
        return ModelJournalRecovery::Unknown;
    };
    let mut feed = Feed::new(&limits, spec.protocol);
    let mut out = Vec::new();
    loop {
        let chunk = match joined(response.next_data(), &cancellation, &http).await {
            Some(Ok(bytes)) => Some(bytes),
            None => None,
            Some(Err(_)) => {
                response.close().await;
                return ModelJournalRecovery::Unknown;
            }
        };
        let pushed = feed.push(chunk.as_deref(), decoder.as_mut(), &mut out, |_| {});
        out.clear();
        if let Err(error) = pushed {
            response.close().await;
            let FeedError::Decode(error) = error else {
                return ModelJournalRecovery::Unknown;
            };
            let error = error.into_model_error();
            return if error.kind() == ModelErrorKind::IncompleteResponse {
                ModelJournalRecovery::Unknown
            } else {
                ModelJournalRecovery::Failure(Box::new(error), None)
            };
        }
        if chunk.is_none() {
            break;
        }
    }
    match decoder.finish() {
        Ok(model_response) => {
            let usage = model_response.usage();
            ModelJournalRecovery::Response(Box::new(model_response), usage)
        }
        Err(error) => {
            let error = error.into_model_error();
            if error.kind() == ModelErrorKind::IncompleteResponse {
                ModelJournalRecovery::Unknown
            } else {
                ModelJournalRecovery::Failure(Box::new(error), None)
            }
        }
    }
}

/// Classifies a non-success response: the route's hook first, then a 401,
/// exhausted entitlement and the statuses the retry policy owns.
async fn error_response(
    dispatch: &Dispatch,
    call: &Call,
    head: Head,
    http: &HttpCancellation,
) -> End {
    let Ok(bytes) = error_body(head.body, call.cancellation(), http).await else {
        return End::Fail(ModelError::new(
            ModelErrorKind::ResourceLimit,
            "provider error body exceeded its bound",
        ));
    };
    let status = head.status.as_u16();
    // An opted-in route's 401 that wraps an upstream overload spends the
    // 503 budget: it never claims a refresh or names the credential.
    let classified = if status == 401
        && dispatch.spec.hooks.wrapped_overload
        && errors::wraps_upstream_overload(&bytes)
    {
        503
    } else {
        status
    };
    if classified == status
        && let Some(mut error) = errors::route_error(
            dispatch.spec,
            &dispatch.model,
            status,
            &head.headers,
            &bytes,
        )
    {
        dispatch.attach_context(&mut error, Some(status));
        return End::Fail(error);
    }
    let mut error = errors::status_error(dispatch.codec, classified, &bytes);
    dispatch.attach_context(&mut error, Some(status));
    let disabled = retry_disabled(&head.headers);
    if matches!(
        error.kind(),
        ModelErrorKind::QuotaExceeded | ModelErrorKind::Policy
    ) {
        return End::Fail(error);
    }
    if classified == 401 && !disabled {
        return End::Unauthorized(error);
    }
    let advice = head
        .headers
        .get(&HeaderName::from_static("retry-after"))
        .and_then(|value| value.to_str().ok())
        .and_then(retry::retry_after);
    match RetryFailure::status(classified, advice, error.message().to_owned()) {
        Some(failure) if disabled => End::Retry(
            error,
            failure.with_decline(ModelRetryDeclineReason::RetryDisabled),
        ),
        Some(failure) => End::Retry(error, failure),
        None => End::Fail(error),
    }
}

/// Whether a success head carries an event stream. `untyped` admits a head
/// with no `Content-Type` at all.
fn is_event_stream(headers: &Headers, untyped: bool) -> bool {
    let Some(value) = headers.get(&HeaderName::from_static("content-type")) else {
        return untyped;
    };
    value
        .to_str()
        .ok()
        .and_then(|value| value.trim_start().get(..17))
        .is_some_and(|media| media.eq_ignore_ascii_case("text/event-stream"))
}

fn response_request_id(headers: &Headers) -> Option<plakous_model::ModelProviderRequestId> {
    ["x-request-id", "request-id"].into_iter().find_map(|name| {
        headers
            .get(&HeaderName::from_static(name))
            .and_then(|value| value.to_str().ok())
            .and_then(|raw| plakous_model::ModelProviderRequestId::new(raw.trim()).ok())
    })
}

/// Feeds the body's SSE frames to the codec's decoder and forwards events;
/// only the decoder's `finish` produces the terminal response. A stream
/// silent past the stall bound while it streams answer output is cut.
async fn stream(
    dispatch: &Dispatch,
    call: &Call,
    mut body: Body,
    request_id: Option<plakous_model::ModelProviderRequestId>,
    http: &HttpCancellation,
    activity: &mut Activity,
    events: &mut Events,
) -> End {
    let spec = dispatch.spec;
    let dcx = DecodeCx {
        compat: &spec.compat,
        protocol: spec.protocol,
        model: &dispatch.model,
        account: dispatch.account,
        output_limit: dispatch.lowered.output_limit,
    };
    let mut decoder = (dispatch.decoder)(&dcx, request_id);
    let mut feed = Feed::new(&dispatch.limits, dispatch.spec.protocol);
    let mut out = Vec::new();
    let mut loss = ModelRetryLoss::default();
    let mut delivered = false;
    let mut answered = false;
    loop {
        let chunk = match activity.deadline(dispatch.limits.stall) {
            None => Some(joined(body.next_chunk(), call.cancellation(), http).await),
            Some(at) => {
                let pull = std::pin::pin!(joined(body.next_chunk(), call.cancellation(), http));
                let stall = std::pin::pin!(sleep(at.saturating_duration_since(Instant::now())));
                match select(pull, stall).await {
                    Either::Left((chunk, _)) => Some(chunk),
                    // Cancel the pull and still join it, as `joined` does.
                    Either::Right(((), pull)) => {
                        http.cancel();
                        let _ = pull.await;
                        None
                    }
                }
            }
        };
        let Some(chunk) = chunk else {
            let _ = body.close().await;
            let error = activity.stalled(Instant::now());
            let detail = "stream idle timeout".to_owned();
            let failure =
                RetryFailure::interrupted(ModelTransportFault::Timeout, detail, delivered, loss);
            return End::Retry(error, failure);
        };
        let eof = chunk.is_none();
        let bytes = match chunk {
            Some(Ok(bytes)) => {
                activity.observe_bytes(&bytes);
                Some(bytes)
            }
            None => None,
            Some(Err(failure)) => {
                let _ = body.close().await;
                let error = errors::transport_error(failure);
                return match retry::transport_fault(failure) {
                    Some(fault) if failure.kind() != ErrorKind::Cancelled => {
                        let detail = format!("{failure:?}");
                        let interrupted = RetryFailure::interrupted(fault, detail, delivered, loss);
                        End::Retry(
                            error,
                            interrupted.with_phase(retry::retry_phase(failure.phase())),
                        )
                    }
                    _ => End::Fail(error),
                };
            }
        };
        let pushed = match feed.push(bytes.as_deref(), decoder.as_mut(), &mut out, |progress| {
            activity.observe(progress, Instant::now());
        }) {
            Err(FeedError::ByteLimit) => {
                let _ = body.close().await;
                return End::Fail(ModelError::new(
                    ModelErrorKind::ResourceLimit,
                    "stream byte limit exceeded",
                ));
            }
            Err(FeedError::Decode(error)) => Err(error),
            Ok(()) => Ok(()),
        };
        for event in out.drain(..) {
            loss.observe(&event);
            delivered = true;
            answered |= answers(&event);
            if events.send(Ok(event)).await.is_err() {
                let _ = body.close().await;
                return End::Fail(ModelError::cancelled());
            }
        }
        // Content-free: it neither delivers output nor answers.
        if let Some(activity) = activity.emit(Instant::now(), false)
            && events
                .send(Ok(ModelEvent::StreamActivity(activity)))
                .await
                .is_err()
        {
            let _ = body.close().await;
            return End::Fail(ModelError::cancelled());
        }
        if let Err(error) = pushed {
            let _ = body.close().await;
            return decode_failure(error, call, delivered, answered, loss);
        }
        if eof {
            break;
        }
    }
    match decoder.finish() {
        Ok(response) => {
            if let Some(activity) = activity.emit(Instant::now(), true) {
                let _ = events.send(Ok(ModelEvent::StreamActivity(activity))).await;
            }
            let _ = events
                .send(Ok(ModelEvent::ResponseCompleted(response)))
                .await;
            End::Done
        }
        Err(error) => decode_failure(error, call, delivered, answered, loss),
    }
}

/// One body's SSE framing and stream budgets, feeding the codec's decoder.
/// A live stream and a journal recovery decode the same bytes through it.
struct Feed {
    sse: SseDecoder,
    strict: bool,
    remaining_bytes: usize,
    remaining_events: usize,
}

/// Why a chunk could not be fed.
enum FeedError {
    /// The chunk passes the byte budget; none of it was decoded.
    ByteLimit,
    /// Framing, the event budget or the decoder refused.
    Decode(DecodeError),
}

impl Feed {
    fn new(limits: &DispatchLimits, protocol: &str) -> Self {
        Self {
            sse: SseDecoder::new(limits.sse),
            strict: protocol.starts_with("xai.") || protocol == "openrouter.responses.v1",
            remaining_bytes: limits.max_bytes,
            remaining_events: limits.max_events,
        }
    }

    /// Feeds one body chunk, or end of body as `None`, to `decoder`, which
    /// appends its events to `out`; `progress` sees the decoder's progress
    /// after each frame. A `[DONE]` sentinel spends no event budget, and a
    /// residual unterminated frame at end of body is truncation.
    fn push(
        &mut self,
        chunk: Option<&[u8]>,
        decoder: &mut dyn StreamDecoder,
        out: &mut Vec<ModelEvent>,
        mut progress: impl FnMut(Progress),
    ) -> Result<(), FeedError> {
        let framing = |error: crate::transport::SseError| {
            FeedError::Decode(match error {
                crate::transport::SseError::ResourceLimit(_) => {
                    ModelError::new(ModelErrorKind::ResourceLimit, error.to_string()).into()
                }
                _ => DecodeError::invalid_event(error.to_string()),
            })
        };
        let mut decode = |frame: crate::transport::SseMessage| -> Result<(), DecodeError> {
            if frame.data().trim() != "[DONE]" {
                self.remaining_events = self.remaining_events.checked_sub(1).ok_or_else(|| {
                    ModelError::new(ModelErrorKind::ResourceLimit, "stream event limit exceeded")
                })?;
            }
            decoder.push(frame, out)?;
            if let Some(at) = decoder.progress() {
                progress(at);
            }
            Ok(())
        };
        if let Some(bytes) = chunk {
            self.remaining_bytes = self
                .remaining_bytes
                .checked_sub(bytes.len())
                .ok_or(FeedError::ByteLimit)?;
            let mut result = Ok(());
            self.sse
                .push_until(bytes, |frame| {
                    result = decode(frame);
                    result.is_err()
                })
                .map_err(framing)?;
            result.map_err(FeedError::Decode)
        } else {
            self.sse
                .finish_framed(self.strict)
                .map_err(framing)?
                .ok_or_else(|| FeedError::Decode(DecodeError::incomplete()))?
                .into_iter()
                .try_for_each(decode)
                .map_err(FeedError::Decode)
        }
    }
}

/// Answer text, a citation or a tool call, not reasoning.
fn answers(event: &ModelEvent) -> bool {
    use plakous_model::BlockStart;
    match event {
        ModelEvent::TextDelta(_) | ModelEvent::ToolInputDelta(_) | ModelEvent::CitationAdded(_) => {
            true
        }
        ModelEvent::BlockStarted(started) => matches!(
            started.block(),
            BlockStart::Text { .. } | BlockStart::ToolCall { .. }
        ),
        _ => false,
    }
}

/// A decode failure replays only when the stream was cut short or the
/// provider named a transient refusal in band. A server error replays only
/// before answer output; a Chat upstream deadline replays at most once.
fn decode_failure(
    error: DecodeError,
    call: &Call,
    delivered: bool,
    answered: bool,
    loss: ModelRetryLoss,
) -> End {
    let class = error.in_band_class();
    let error = error.into_model_error();
    match class {
        None if error.kind() != ModelErrorKind::IncompleteResponse => return End::Fail(error),
        Some(InBand::ServerError) if answered => return End::Fail(error),
        Some(InBand::Deadline) if call.deadline_replayed.swap(true, Ordering::Relaxed) => {
            return End::Fail(error);
        }
        _ => {}
    }
    let fault = match error.kind() {
        ModelErrorKind::IncompleteResponse => ModelTransportFault::EndOfStream,
        ModelErrorKind::RateLimited => ModelTransportFault::RateLimited,
        ModelErrorKind::Unavailable => ModelTransportFault::Overloaded,
        ModelErrorKind::Timeout => ModelTransportFault::Timeout,
        _ => return End::Fail(error),
    };
    let detail = match fault {
        ModelTransportFault::RateLimited => "in-band refusal (provider rate limited)",
        ModelTransportFault::Overloaded => "in-band refusal (provider overloaded)",
        ModelTransportFault::Timeout => "in-band refusal (provider timed out)",
        _ => error.message(),
    }
    .to_owned();
    End::Retry(
        error,
        RetryFailure::interrupted(fault, detail, delivered, loss),
    )
}

/// Runs `work`; on caller cancellation, cancels the exchange and still
/// joins `work`, so transport cleanup is never detached.
pub(crate) async fn joined<F: Future>(
    work: F,
    cancellation: &CancellationToken,
    http: &HttpCancellation,
) -> F::Output {
    let mut work = std::pin::pin!(work);
    match select(work.as_mut(), cancellation.cancelled()).await {
        Either::Left((output, _)) => output,
        Either::Right(((), _)) => {
            http.cancel();
            work.await
        }
    }
}

fn input_tokens(lowered: &Lowered) -> u64 {
    u64::try_from(lowered.body.len()).unwrap_or(u64::MAX).max(1)
}

/// The caller's wall-clock deadline on the monotonic clock.
fn deadline_instant(at: Timestamp) -> Option<Instant> {
    let at = UNIX_EPOCH.checked_add(Duration::new(at.seconds(), at.nanoseconds()))?;
    Some(Instant::now() + at.duration_since(wall_now()?).unwrap_or_default())
}

/// UTC, for deadlines and HTTP-date retry advice; an unscoped wasm caller
/// has no wall clock.
#[cfg_attr(
    not(target_arch = "wasm32"),
    allow(
        clippy::unnecessary_wraps,
        reason = "the scoped wasm clock may be absent"
    )
)]
fn wall_now() -> Option<SystemTime> {
    #[cfg(target_arch = "wasm32")]
    {
        let now = plakous_model::local_runtime::wall_now()?;
        UNIX_EPOCH.checked_add(Duration::new(now.seconds(), now.nanoseconds()))
    }
    #[cfg(not(target_arch = "wasm32"))]
    Some(SystemTime::now())
}

/// A response head and its body.
pub(crate) struct Head {
    pub(crate) status: crate::transport::StatusCode,
    pub(crate) headers: Headers,
    pub(crate) body: Body,
}

pub(crate) async fn error_body(
    mut body: Body,
    cancellation: &CancellationToken,
    http: &HttpCancellation,
) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::new();
    while !cancellation.is_cancelled() {
        match joined(body.next_chunk(), cancellation, http).await {
            Some(Ok(chunk)) if chunk.len() <= MAX_ERROR_BODY - bytes.len() => {
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(failure)) if !matches!(failure.kind(), ErrorKind::LimitExceeded(_)) => break,
            None => break,
            _ => {
                let _ = body.close().await;
                return Err(());
            }
        }
    }
    let _ = body.close().await;
    Ok(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
pub use crate::transport::Client;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type Body = crate::transport::ResponseBody;

#[cfg(not(target_arch = "wasm32"))]
fn upstream(transport: &RouteTransport) -> Result<Client, ModelError> {
    if let Some(client) = transport.custom_client() {
        return Ok(transport.client(client.clone()));
    }
    let client = Client::new(Limits::for_streaming_inference()).map_err(|_| {
        let message = "the HTTP client could not be configured";
        errors::unsent(ModelErrorKind::Unavailable, Rejection::Unavailable, message)
    })?;
    Ok(transport.client(client))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn send(
    client: &Client,
    request: Request,
    control: ExchangeControl,
) -> Result<Head, Failure> {
    let response = client.execute(request, control).await?;
    let (status, headers) = (response.status(), response.headers().clone());
    Ok(Head {
        status,
        headers,
        body: response.into_body(),
    })
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
pub struct Client {
    relay: Arc<crate::transport::relay::RelayClient>,
    limits: Limits,
}

#[cfg(target_arch = "wasm32")]
impl Client {
    pub(crate) fn relayed_route(transport: &RouteTransport, limits: Limits) -> Option<Self> {
        Some(Self {
            relay: transport.gateway()?.clone(),
            limits,
        })
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }
}

/// The host holds no upstream credentials: only a credential gateway sends.
#[cfg(target_arch = "wasm32")]
fn upstream(transport: &RouteTransport) -> Result<Client, ModelError> {
    Client::relayed_route(transport, Limits::for_streaming_inference()).ok_or_else(|| {
        let message = "a hosted route sends only through a credential gateway";
        errors::unsent(
            ModelErrorKind::InvalidConfiguration,
            Rejection::Binding,
            message,
        )
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn send(
    client: &Client,
    request: Request,
    control: ExchangeControl,
) -> Result<Head, Failure> {
    let response = client
        .relay
        .execute(client.limits(), request, control.with_exact_fence())
        .await?;
    let (status, headers) = (
        response.status(),
        Headers::from_host(response.headers().clone()),
    );
    Ok(Head {
        status,
        headers,
        body: Body(Box::new(response)),
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct Body(Box<crate::transport::relay::RelayResponse>);

#[cfg(target_arch = "wasm32")]
impl Body {
    pub(crate) async fn next_chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        self.0.next_data().await
    }

    pub(crate) async fn close(self) -> Result<(), Failure> {
        (*self.0).close().await;
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
pub(crate) mod tests;
