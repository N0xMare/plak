//! Physical dispatch of one admitted attempt: preflight, send, body decode and stream collection.

use crate::exchange::family::{
    AuthorizedHead, BodyPull, Generation, GenerationTransport, RetryFailure, TransportRejection,
    pull_body, read_complete_error_body,
};
use crate::exchange::{family::Response, time};
#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai",
        all(
            not(target_arch = "wasm32"),
            any(feature = "xai", feature = "openrouter")
        )
    )
))]
use plakous_model::ResolvedModelDescriptor;

use super::{
    Client, Digest, DigestDomain, FailurePoint, FamilyCoreError, HeaderName, HttpCancellationToken,
    HttpErrorKind, ModelProviderRequestId, ModelTransportFault, PhysicalRequestBinding,
    PhysicalRequestOutcome, ReplaySafety, ResponseBody, ResponsesAttempt,
    ResponsesAttemptDialectData, ResponsesAttemptError, ResponsesAttemptResponse,
    ResponsesAttemptTerminal, ResponsesAuthSlots, ResponsesAuthorizationAdapter,
    ResponsesContentPart, ResponsesDispatchRejection, ResponsesFamilySseDecoder,
    ResponsesFamilyStreamError, ResponsesFamilyStreamEvent, ResponsesHttpStatusClass,
    ResponsesObservation, ResponsesOutputItem, ResponsesPhysicalDispatchBinding,
    ResponsesPreflightFn, ResponsesPreflightRequest, ResponsesPreparedPhysicalRequest,
    ResponsesProjectError, ResponsesProviderError, ResponsesProviderErrorClass,
    ResponsesProviderRequestBinding, ResponsesReplayProjection, ResponsesResponse,
    ResponsesRevalidationRequest, ResponsesStorageMode, ResponsesStreamDialectData,
    ResponsesStreamEventKind, ResponsesStreamLimits, RetryPolicy, StatusCode,
    TERMINAL_RESPONSE_DIGEST_REVISION, monotonic_now, mpsc, parse_provider_error_with_policy,
    physical_request_digest, project_terminal_response_with_model_binding, provider_error_object,
    request_body_digest, retry_after_seconds,
};
use super::{ResponsesProviderErrorPolicy, ResponsesResponseLimits};

pub(super) fn admit_attempt(attempt: &ResponsesAttempt) -> Result<(), FamilyCoreError> {
    attempt.core.mark_admitted()?;
    attempt.core.mark_service_admitted()?;
    if attempt.binding.operation().replay_safety() == ReplaySafety::ServerEffect {
        attempt.core.declare_server_effect()?;
    }
    Ok(())
}

pub(super) type AttemptResult = Result<ResponsesAttemptResponse, ResponsesAttemptError>;
type RequestLog = (String, String, usize);

pub(super) async fn execute_admitted<D, G>(
    client: &Client,
    dialect: &D,
    data: ResponsesAttemptDialectData,
    authorization: ResponsesAuthorizationAdapter<D, G>,
    attempt: &mut ResponsesAttempt,
    generation: Generation,
) -> (AttemptResult, Option<RequestLog>)
where
    D: Send + Sync + 'static,
    G: Send + 'static,
{
    let prepared =
        match prepare_dispatch(dialect, authorization.preflight, data.auth_slots, attempt).await {
            Ok(prepared) => prepared,
            Err(error) => return (Err(error), None),
        };
    let log = RetryFailure::request_log(&prepared.0.request);
    let result = exchange_prepared(
        client,
        dialect,
        data,
        authorization,
        attempt,
        generation,
        prepared,
    )
    .await;
    (result, Some(log))
}

#[allow(
    clippy::result_large_err,
    reason = "the attempt error is returned once per attempt from a future that already holds it"
)]
async fn exchange_prepared<D: Send + Sync + 'static, G: Send + 'static>(
    client: &Client,
    dialect: &D,
    data: ResponsesAttemptDialectData,
    authorization: ResponsesAuthorizationAdapter<D, G>,
    attempt: &mut ResponsesAttempt,
    generation: Generation,
    (prepared, dispatch_binding): (
        ResponsesPreparedPhysicalRequest<G>,
        ResponsesPhysicalDispatchBinding,
    ),
) -> AttemptResult {
    let ResponsesPreparedPhysicalRequest {
        request,
        mut response_head_guard,
        ..
    } = prepared;
    let fence = attempt.dispatch_fence.clone();
    #[cfg(all(
        feature = "gateway-client",
        any(
            feature = "openai",
            all(
                not(target_arch = "wasm32"),
                any(feature = "xai", feature = "openrouter")
            )
        )
    ))]
    let fence = match (fence, &attempt.journal_decoder) {
        (Some(fence), Some(decoder)) => Some(super::super::model_host::journal::bind_decoder(
            &fence,
            decoder,
            data.execution,
            dispatch_binding.request(),
        )),
        (fence, _) => fence,
    };
    let transport = GenerationTransport::new(&generation, None).for_round(
        attempt.ordinary_round,
        attempt.hard_deadline,
        fence.as_ref(),
        attempt.dispatch_parking.as_ref(),
    );
    let http_cancellation = transport.cancellation().clone();
    let revalidation = ResponsesRevalidationRequest {
        authority: &attempt.authority,
        binding: &dispatch_binding,
        cancellation: &attempt.cancellation,
        deadline: attempt.deadline,
        response_head_guard: &mut response_head_guard,
    };
    if let Err(rejection) = (authorization.revalidate)(dialect, revalidation) {
        finish_definite_rejection(attempt);
        if attempt.cancellation.is_cancelled() {
            return Err(attempt.cancelled_error());
        }
        if monotonic_now() >= attempt.deadline {
            return Err(attempt.deadline_error());
        }
        return Err(ResponsesAttemptError::Revalidation {
            physical: attempt.physical(),
            rejection,
            facts: attempt.facts(),
        });
    }
    let parked_before = attempt
        .dispatch_parking
        .as_ref()
        .map(plakous_model::ModelDispatchParking::parked);
    let head = transport
        .send_authorized(client, request, &attempt.cancellation)
        .await;
    // Time parked during this send moved its head deadline; the attempt's
    // later reads keep the same shift.
    if let (Some(parking), Some(before)) = (&attempt.dispatch_parking, parked_before) {
        let parked = parking.parked().saturating_sub(before);
        attempt.deadline = attempt
            .deadline
            .checked_add(parked)
            .unwrap_or(attempt.deadline);
    }
    let response = match head {
        AuthorizedHead::Ready(response) => response,
        AuthorizedHead::Cancelled => {
            finish_after_authorization(attempt);
            return Err(attempt.cancelled_error());
        }
        AuthorizedHead::Deadline => {
            finish_after_authorization(attempt);
            return Err(attempt.deadline_error());
        }
    };
    // The credential/authorization lease is deliberately retained until the
    // exact response-head outcome (including transport failure) is known.
    if let Err(failure) = &response
        && let Some(settle) = authorization.transport_failed
    {
        settle(&mut response_head_guard, *failure);
    }
    drop(response_head_guard);
    let response = match response {
        Ok(response) => response,
        Err(source) => {
            let outcome = if TransportRejection::from_failure(source).is_some() {
                PhysicalRequestOutcome::DefiniteRejection
            } else {
                PhysicalRequestOutcome::AmbiguousPostSend
            };
            finish_generation(attempt, outcome)?;
            return Err(attempt.transport_error(source));
        }
    };

    attempt.stream.retry_disabled = crate::transport::retry_disabled(response.headers());
    if response.status() != StatusCode::OK {
        return classify_error_response(response, attempt, &http_cancellation, &data).await;
    }
    decode_response(
        response,
        attempt,
        &http_cancellation,
        data,
        dispatch_binding.request(),
    )
    .await
}

#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain physical authority"
)]
async fn prepare_dispatch<D: Send + Sync + 'static, G: Send + 'static>(
    dialect: &D,
    preflight: ResponsesPreflightFn<D, G>,
    auth_slots: ResponsesAuthSlots,
    attempt: &mut ResponsesAttempt,
) -> Result<
    (
        ResponsesPreparedPhysicalRequest<G>,
        ResponsesPhysicalDispatchBinding,
    ),
    ResponsesAttemptError,
> {
    let Some(generation) = attempt
        .core
        .observation_snapshot()
        .physical_attempts
        .checked_add(1)
    else {
        return Err(fail_observation(attempt, FamilyCoreError::InvalidAdmission));
    };
    let expected = PhysicalRequestBinding::new(attempt.binding.clone(), generation);
    let request = ResponsesPreflightRequest {
        authority: &attempt.authority,
        physical: expected.clone(),
        body: &attempt.body,
        cancellation: &attempt.cancellation,
        deadline: attempt.deadline,
    };
    let prepared = run_preflight(dialect, preflight, request)
        .await
        .map_err(|error| {
            finish_before_dispatch(attempt);
            match error {
                PreflightFailure::Rejected(rejection) => ResponsesAttemptError::Preflight {
                    physical: attempt.physical(),
                    rejection,
                    facts: attempt.facts(),
                },
                PreflightFailure::Cancelled => attempt.cancelled_error(),
                PreflightFailure::Deadline => attempt.deadline_error(),
            }
        })?;
    if prepared.physical != expected
        || prepared.request.body().as_ref() != attempt.body.as_ref()
        || request_body_digest(prepared.request.body().as_ref()).ok()
            != Some(attempt.binding.operation().request_body())
    {
        finish_before_dispatch(attempt);
        return Err(attempt.request_binding_error());
    }
    ensure_running(attempt)?;
    let (route_digest, request_digest) = physical_request_digest(
        &expected,
        &prepared.credential_authority,
        &prepared.request,
        &prepared.header_bindings,
    )
    .map_err(|_| {
        finish_before_dispatch(attempt);
        attempt.request_binding_error()
    })?;
    let dispatch_binding = ResponsesPhysicalDispatchBinding {
        physical: expected,
        route: route_digest,
        credential_authority: prepared.credential_authority.clone(),
        auth_slots,
        request: request_digest,
    };
    attempt.physical = Some(dispatch_binding.clone());
    attempt
        .core
        .physical_request_started()
        .map_err(|source| fail_observation(attempt, source))?;
    if !attempt
        .core
        .authorize_generation(generation, auth_slots.mask())
        .map_err(|source| fail_definite_rejection(attempt, source))?
    {
        finish_definite_rejection(attempt);
        return Err(attempt.request_binding_error());
    }
    ensure_running_after_start(attempt)?;
    Ok((prepared, dispatch_binding))
}

#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain physical authority"
)]
async fn classify_error_response(
    response: Response,
    attempt: &mut ResponsesAttempt,
    http_cancellation: &HttpCancellationToken,
    data: &ResponsesAttemptDialectData,
) -> Result<ResponsesAttemptResponse, ResponsesAttemptError> {
    let status = response.status();
    let retry_disabled = crate::transport::retry_disabled(response.headers());
    let mut class = classify_status(status);
    let outcome = status_outcome(status);
    let retry_after = response
        .headers()
        .get(&HeaderName::from_static("retry-after"))
        .and_then(|value| value.to_str().ok())
        .and_then(retry_after_seconds);
    let provider = match read_complete_error_body(
        response.into_body(),
        &attempt.cancellation,
        time::from_model(attempt.deadline),
        http_cancellation,
    )
    .await
    {
        Ok(bytes) => bytes.as_ref().and_then(|bytes| {
            let value = serde_json::from_slice(bytes).ok()?;
            parse_provider_error_with_policy(
                provider_error_object(&value),
                data.error_limits,
                data.provider_error_policy,
            )
            .ok()
        }),
        Err(source) => {
            finish_generation(attempt, outcome)?;
            return Err(attempt.transport_error(source));
        }
    };
    finish_generation(attempt, outcome)?;
    if provider
        .as_ref()
        .is_some_and(|error| error.class() == ResponsesProviderErrorClass::Quota)
    {
        class = ResponsesHttpStatusClass::Quota;
    } else if data.wrapped_overload
        && status == StatusCode::UNAUTHORIZED
        && provider.as_ref().is_some_and(wraps_upstream_overload)
    {
        class = ResponsesHttpStatusClass::WrappedOverload;
    }
    // A named tier's entitlement refusal has no documented error shape.
    // Surface the status as received instead of probing it with another turn.
    let tier_refused = attempt.named_service_tier
        && status.is_client_error()
        && !matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        );
    let retry_disabled = retry_disabled
        || tier_refused
        || provider
            .as_ref()
            .is_some_and(|error| error.class() == ResponsesProviderErrorClass::Quota);
    // The status ends this request whether or not a retry follows; a
    // retry evaluation overwrites it with its decision. Exhausted quota
    // names no refusal class.
    attempt.core.observations_ref().record_failure(
        if outcome == PhysicalRequestOutcome::DefiniteRejection {
            FailurePoint::Refused
        } else {
            FailurePoint::AfterSend
        },
        Some(plakous_model::ModelRetryPhase::ResponseHead.as_str()),
        (class != ResponsesHttpStatusClass::Quota)
            .then(|| {
                crate::exchange::attempt::ProviderRefusal::from_http_status(
                    refusal_status(status, class).as_u16(),
                )
            })
            .flatten(),
        false,
        None,
    );
    Err(ResponsesAttemptError::HttpStatus {
        physical: attempt.physical(),
        status,
        class,
        provider,
        retry_after,
        retry_disabled,
        tier_refused,
        facts: attempt.facts(),
    })
}

#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain physical authority"
)]
async fn decode_response(
    response: Response,
    attempt: &mut ResponsesAttempt,
    http_cancellation: &HttpCancellationToken,
    data: ResponsesAttemptDialectData,
    physical_request: Digest,
) -> Result<ResponsesAttemptResponse, ResponsesAttemptError> {
    attempt
        .core
        .observe_provider_accepted()
        .map_err(|source| fail_observation(attempt, source))?;
    let provider_request_id =
        response_request_id(response.headers(), data.provider_request_id_header.as_ref()).map_err(
            |()| {
                finish_physical(attempt, PhysicalRequestOutcome::AcceptedDisconnect);
                ResponsesAttemptError::ResponseMetadata {
                    physical: attempt.physical(),
                    facts: attempt.facts(),
                }
            },
        )?;
    if !is_event_stream(response.headers(), data.allow_missing_sse_content_type) {
        let _ = response.into_body().close().await;
        finish_physical(attempt, PhysicalRequestOutcome::AcceptedDisconnect);
        return Err(ResponsesAttemptError::ContentType {
            physical: attempt.physical(),
            facts: attempt.facts(),
        });
    }
    attempt
        .core
        .begin_decoding()
        .map_err(|source| fail_observation(attempt, source))?;
    attempt.stream.started = true;
    let mut body = Some(response.into_body());
    let result = decode_body(
        &mut body,
        http_cancellation,
        data,
        physical_request,
        provider_request_id,
        attempt,
    )
    .await;
    attempt.stream.observe_gap(monotonic_now());
    emit_activity(attempt, true);
    if result.is_err()
        && let Some(body) = body
    {
        let _ = body.close().await;
    }
    result
}

#[allow(
    clippy::result_large_err,
    reason = "the attempt error is returned once per attempt from a future that already holds it"
)]
pub(super) async fn decode_body(
    body_slot: &mut Option<ResponseBody>,
    http_cancellation: &HttpCancellationToken,
    data: ResponsesAttemptDialectData,
    physical_request: Digest,
    provider_request_id: Option<ModelProviderRequestId>,
    attempt: &mut ResponsesAttempt,
) -> Result<ResponsesAttemptResponse, ResponsesAttemptError> {
    let model_binding = data.stream.model_binding();
    let stop_at_typed_terminal = data.stream.typed_terminal_cutoff();
    let mut collector = StreamCollector::new(data.stream, data.stream_limits);
    let mut delivery = ObservationDelivery::new(attempt.observations.clone());
    let Some(body) = body_slot.as_mut() else {
        return Err(fail_observation(attempt, FamilyCoreError::InvalidAdmission));
    };
    loop {
        let deadline = match (attempt.stream.semantic_deadline(), attempt.hard_deadline) {
            (Some(semantic), Some(hard)) => Some(semantic.min(hard)),
            (semantic, hard) => semantic.or(hard),
        };
        match pull_body(
            body,
            &attempt.cancellation,
            deadline.map(time::from_model),
            http_cancellation,
        )
        .await
        {
            BodyPull::Ready(Some(Ok(bytes))) => {
                attempt.stream.observe_comments(&bytes);
                let events = collector
                    .push(&bytes)
                    .map_err(|failure| fail_decoded_stream(attempt, failure))?;
                deliver(attempt, &mut delivery, events);
                if stop_at_typed_terminal && collector.terminal.is_some() {
                    break;
                }
            }
            BodyPull::Ready(Some(Err(source))) => {
                return Err(match source.kind() {
                    HttpErrorKind::Cancelled => {
                        let _ = attempt.core.claim_and_close_protocol_failure();
                        attempt.cancelled_error()
                    }
                    HttpErrorKind::DeadlineExceeded => {
                        close_interrupted_stream(attempt);
                        attempt.deadline_error()
                    }
                    _ => {
                        close_interrupted_stream(attempt);
                        attempt.transport_error(source)
                    }
                });
            }
            BodyPull::Ready(None) => break,
            BodyPull::Cancelled => {
                let _ = attempt.core.claim_and_close_protocol_failure();
                return Err(attempt.cancelled_error());
            }
            BodyPull::Deadline => {
                close_interrupted_stream(attempt);
                return Err(attempt.deadline_error());
            }
        }
    }
    let (residual, terminal) = collector
        .finish()
        .map_err(|failure| fail_decoded_stream(attempt, failure))?;
    deliver(attempt, &mut delivery, residual);
    if model_binding == crate::families::responses::ResponseModelBinding::ExactRequest
        && terminal
            .response_model()
            .is_some_and(|model| model != attempt.authority.artifact_binding().model().as_str())
    {
        return Err(fail_stream(
            attempt,
            CollectorFailure::Stream(ResponsesFamilyStreamError::InvalidField("response.model")),
        ));
    }
    let refused_in_band = in_band_refusal(&terminal, attempt.stream.activity.output_started);
    // Observation may name protocol completion only after aggregate and model
    // binding validation. Other early closes retain incomplete evidence.
    if stop_at_typed_terminal
        && let Some(body) = body_slot.take()
        && let Err(source) = body.close_after_protocol_terminal().await
    {
        let _ = attempt.core.claim_and_close_protocol_failure();
        return Err(attempt.transport_error(source));
    }
    if refused_in_band.is_none() {
        attempt
            .core
            .mark_decoded()
            .map_err(|source| fail_observation(attempt, source))?;
    }
    let terminal_bytes = serde_json::to_vec(terminal.native())
        .map_err(|_| fail_observation(attempt, FamilyCoreError::InvalidAdmission))?;
    let terminal_response = Digest::sha256(
        DigestDomain::ProviderOperation,
        TERMINAL_RESPONSE_DIGEST_REVISION,
        &[b"responses-terminal-native-json-v2", &terminal_bytes],
    )
    .map_err(|_| fail_observation(attempt, FamilyCoreError::InvalidAdmission))?;
    let provider_request = ResponsesProviderRequestBinding::new(
        physical_request,
        terminal_response,
        provider_request_id,
    )
    .map_err(|source| {
        finish_physical(attempt, PhysicalRequestOutcome::AcceptedDisconnect);
        ResponsesAttemptError::Projection {
            physical: attempt.physical(),
            source,
            facts: attempt.facts(),
        }
    })?;
    let terminal = project_terminal(
        terminal,
        &data.replay,
        data.storage,
        provider_request,
        model_binding,
    )
    .map_err(|source| {
        finish_physical(attempt, PhysicalRequestOutcome::AcceptedDisconnect);
        ResponsesAttemptError::Projection {
            physical: attempt.physical(),
            source,
            facts: attempt.facts(),
        }
    })?;
    if terminal.is_completed() {
        attempt
            .core
            .terminal_success()
            .map_err(|source| fail_observation(attempt, source))?;
        attempt
            .core
            .mark_terminal()
            .map_err(|source| fail_observation(attempt, source))?;
    } else if let Some(fault) = refused_in_band {
        // The retry loop replays it, or ends it with this terminal.
        close_interrupted_stream(attempt);
        if attempt.stream.interrupted {
            attempt.stream.refused_in_band = Some(fault);
        }
    } else {
        finish_physical(attempt, PhysicalRequestOutcome::AcceptedDisconnect);
    }
    let Some(physical) = attempt.physical.clone() else {
        return Err(fail_observation(attempt, FamilyCoreError::InvalidAdmission));
    };
    Ok(ResponsesAttemptResponse {
        binding: attempt.binding.clone(),
        physical,
        terminal,
        facts: attempt.facts(),
        observations_delivered: delivery.observations_delivered,
        observations_dropped: delivery.observations_dropped,
    })
}

pub(super) enum PreflightFailure {
    Rejected(ResponsesDispatchRejection),
    Cancelled,
    Deadline,
}

pub(super) async fn run_preflight<'a, D, G>(
    dialect: &'a D,
    preflight: ResponsesPreflightFn<D, G>,
    request: ResponsesPreflightRequest<'a>,
) -> Result<ResponsesPreparedPhysicalRequest<G>, PreflightFailure>
where
    D: Send + Sync + 'static,
    G: Send + 'static,
{
    let cancellation = request.cancellation.clone();
    let deadline = request.deadline;
    if cancellation.is_cancelled() {
        return Err(PreflightFailure::Cancelled);
    }
    if monotonic_now() >= deadline {
        return Err(PreflightFailure::Deadline);
    }
    let future = preflight(dialect, request);
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(PreflightFailure::Cancelled),
        () = time::sleep_until(time::from_model(deadline)) => {
            Err(PreflightFailure::Deadline)
        }
        result = future => result.map_err(PreflightFailure::Rejected),
    }
}

pub(super) struct StreamCollector {
    decoder: ResponsesFamilySseDecoder,
    terminal: Option<RawTerminal>,
}

#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai",
        all(
            not(target_arch = "wasm32"),
            any(feature = "xai", feature = "openrouter")
        )
    )
))]
pub(in crate::families::responses) async fn decode_journal(
    mut response: crate::transport::relay::RelayResponse,
    data: &ResponsesAttemptDialectData,
    physical: Digest,
    model: &str,
    descriptor: &ResolvedModelDescriptor,
) -> Option<Result<ResponsesAttemptTerminal, plakous_model::ModelError>> {
    let status = response.status();
    if status != StatusCode::OK {
        const MAX_ERROR_BYTES: usize = 256 * 1024;
        let mut body = Vec::new();
        while let Some(frame) = response.next_frame().await {
            if let crate::transport::relay::RelayBodyFrame::Data(bytes) = frame.ok()? {
                let remaining = MAX_ERROR_BYTES.saturating_sub(body.len());
                body.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            }
        }
        let provider = (body.len() < MAX_ERROR_BYTES)
            .then(|| {
                let value = serde_json::from_slice(&body).ok()?;
                parse_provider_error_with_policy(
                    provider_error_object(&value),
                    data.error_limits,
                    data.provider_error_policy,
                )
                .ok()
            })
            .flatten();
        let class = if provider
            .as_ref()
            .is_some_and(|error| error.class() == ResponsesProviderErrorClass::Quota)
        {
            ResponsesHttpStatusClass::Quota
        } else if data.wrapped_overload
            && status == StatusCode::UNAUTHORIZED
            && provider.as_ref().is_some_and(wraps_upstream_overload)
        {
            ResponsesHttpStatusClass::WrappedOverload
        } else {
            classify_status(status)
        };
        return Some(Err(super::super::model_host::http_status_error(
            descriptor,
            status,
            class,
            provider,
            plakous_model::ModelRetryability::Permanent,
        )));
    }
    let headers = response.headers();
    let sse = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map_or(data.allow_missing_sse_content_type, |value| {
            value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
        });
    if !sse {
        return None;
    }
    let request_id = data
        .provider_request_id_header
        .as_ref()
        .and_then(|name| headers.get(name))
        .and_then(|value| value.to_str().ok())
        .and_then(|id| ModelProviderRequestId::new(id).ok());
    let cutoff = data.stream.typed_terminal_cutoff();
    let mut collector = StreamCollector::new(data.stream.clone(), data.stream_limits);
    while let Some(frame) = response.next_frame().await {
        if let crate::transport::relay::RelayBodyFrame::Data(bytes) = frame.ok()?
            && !(cutoff && collector.terminal.is_some())
        {
            collector.push(&bytes).ok()?;
        }
    }
    let (_, terminal) = collector.finish().ok()?;
    let binding = data.stream.model_binding();
    if binding == crate::families::responses::ResponseModelBinding::ExactRequest
        && terminal
            .response_model()
            .is_some_and(|actual| actual != model)
    {
        return None;
    }
    let terminal_bytes = serde_json::to_vec(terminal.native()).ok()?;
    let digest = Digest::sha256(
        DigestDomain::ProviderOperation,
        TERMINAL_RESPONSE_DIGEST_REVISION,
        &[b"responses-terminal-native-json-v2", &terminal_bytes],
    )
    .ok()?;
    let request = ResponsesProviderRequestBinding::new(physical, digest, request_id).ok()?;
    project_terminal(terminal, &data.replay, data.storage, request, binding)
        .ok()
        .map(Ok)
}

impl StreamCollector {
    pub(super) fn new(data: ResponsesStreamDialectData, limits: ResponsesStreamLimits) -> Self {
        Self {
            decoder: ResponsesFamilySseDecoder::new(data, limits),
            terminal: None,
        }
    }

    pub(super) fn push(
        &mut self,
        bytes: &[u8],
    ) -> Result<Vec<ResponsesFamilyStreamEvent>, CollectorFailure> {
        let events = self.decoder.push(bytes).map_err(CollectorFailure::Stream)?;
        self.accept(events)
    }

    pub(super) fn finish(
        &mut self,
    ) -> Result<(Vec<ResponsesFamilyStreamEvent>, RawTerminal), CollectorFailure> {
        let residual = self.decoder.finish().map_err(CollectorFailure::Stream)?;
        let observations = self.accept(residual)?;
        let terminal = self.terminal.take().ok_or(CollectorFailure::Stream(
            ResponsesFamilyStreamError::MissingTerminal,
        ))?;
        Ok((observations, terminal))
    }

    fn accept(
        &mut self,
        events: Vec<ResponsesFamilyStreamEvent>,
    ) -> Result<Vec<ResponsesFamilyStreamEvent>, CollectorFailure> {
        let mut observations = Vec::with_capacity(events.len());
        for event in events {
            let terminal = match event {
                ResponsesStreamEventKind::ResponseCompleted(response) => {
                    Some(RawTerminal::Completed(response))
                }
                ResponsesStreamEventKind::ResponseIncomplete(response) => {
                    Some(RawTerminal::Incomplete(response))
                }
                ResponsesStreamEventKind::ResponseFailed(response) => {
                    Some(RawTerminal::Failed(response))
                }
                ResponsesStreamEventKind::Error(error) => Some(RawTerminal::ProviderError(error)),
                other => {
                    observations.push(other);
                    None
                }
            };
            if let Some(terminal) = terminal
                && self.terminal.replace(terminal).is_some()
            {
                return Err(CollectorFailure::MultipleTerminals);
            }
        }
        Ok(observations)
    }
}

pub(super) struct ObservationDelivery {
    sender: Option<mpsc::Sender<ResponsesObservation>>,
    pub(super) observations_delivered: usize,
    pub(super) observations_dropped: usize,
    visible_observation: bool,
}

impl ObservationDelivery {
    pub(super) const fn new(sender: Option<mpsc::Sender<ResponsesObservation>>) -> Self {
        Self {
            sender,
            observations_delivered: 0,
            observations_dropped: 0,
            visible_observation: false,
        }
    }

    pub(super) fn deliver(&mut self, events: Vec<ResponsesFamilyStreamEvent>) {
        for event in events {
            self.visible_observation |= event_is_visible(&event);
            let Some(sender) = self.sender.clone() else {
                self.observations_dropped = self.observations_dropped.saturating_add(1);
                continue;
            };
            match sender.try_send(ResponsesObservation::Event(event)) {
                Ok(()) => {
                    self.observations_delivered = self.observations_delivered.saturating_add(1);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.observations_dropped = self.observations_dropped.saturating_add(1);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.observations_dropped = self.observations_dropped.saturating_add(1);
                    self.sender = None;
                }
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum CollectorFailure {
    Stream(ResponsesFamilyStreamError),
    MultipleTerminals,
}

pub(super) enum RawTerminal {
    Completed(ResponsesResponse),
    Incomplete(ResponsesResponse),
    Failed(ResponsesResponse),
    ProviderError(ResponsesProviderError),
}

impl RawTerminal {
    fn response_model(&self) -> Option<&str> {
        match self {
            Self::Completed(response) | Self::Incomplete(response) | Self::Failed(response) => {
                Some(response.model())
            }
            Self::ProviderError(_) => None,
        }
    }

    pub(super) fn native(&self) -> &serde_json::Value {
        match self {
            Self::Completed(response) | Self::Incomplete(response) | Self::Failed(response) => {
                response.native()
            }
            Self::ProviderError(error) => error.native(),
        }
    }
}

pub(super) fn project_terminal(
    terminal: RawTerminal,
    replay: &ResponsesReplayProjection,
    storage: ResponsesStorageMode,
    provider_request: ResponsesProviderRequestBinding,
    model_binding: crate::families::responses::ResponseModelBinding,
) -> Result<ResponsesAttemptTerminal, ResponsesProjectError> {
    Ok(match terminal {
        RawTerminal::Completed(response) => {
            ResponsesAttemptTerminal::Completed(project_terminal_response_with_model_binding(
                response,
                replay,
                storage,
                provider_request,
                model_binding,
            )?)
        }
        RawTerminal::Incomplete(response) => {
            ResponsesAttemptTerminal::Incomplete(project_terminal_response_with_model_binding(
                response,
                replay,
                storage,
                provider_request,
                model_binding,
            )?)
        }
        RawTerminal::Failed(response) => {
            ResponsesAttemptTerminal::Failed(project_terminal_response_with_model_binding(
                response,
                replay,
                storage,
                provider_request,
                model_binding,
            )?)
        }
        RawTerminal::ProviderError(error) => ResponsesAttemptTerminal::ProviderError(error),
    })
}

/// An accepted stream that ended in the provider's own rate-limit or overload
/// refusal, or in a `server_error` or `internal_error` before any answer
/// output (text, refusal or tool call) streamed or appeared in the failed
/// response. Other Server-class labels, such as a gateway timeout, keep their
/// failure. Whether replaying it can only cost inference is the retry
/// policy's decision.
pub(super) fn in_band_refusal(
    terminal: &RawTerminal,
    answer_started: bool,
) -> Option<ModelTransportFault> {
    let (error, output) = match terminal {
        RawTerminal::Failed(response) => (response.error()?, response.output()),
        RawTerminal::ProviderError(error) => (error, &[][..]),
        RawTerminal::Completed(_) | RawTerminal::Incomplete(_) => return None,
    };
    if error.class() == ResponsesProviderErrorClass::RateLimited {
        return Some(ModelTransportFault::RateLimited);
    }
    if error.code() == Some("server_is_overloaded")
        || (error.class() == ResponsesProviderErrorClass::Server
            && error.kind() == Some("provider_overloaded"))
    {
        return Some(ModelTransportFault::Overloaded);
    }
    if error.class() != ResponsesProviderErrorClass::Server {
        return None;
    }
    let labels = [error.code(), error.kind()];
    (labels
        .into_iter()
        .flatten()
        .any(|label| matches!(label, "server_error" | "internal_error"))
        && !answer_started
        && !output.iter().any(output_item_is_answer))
    .then_some(ModelTransportFault::ServerError)
}

/// Delivers one batch of events and records what the stream has shown.
pub(super) fn deliver(
    attempt: &mut ResponsesAttempt,
    delivery: &mut ObservationDelivery,
    events: Vec<ResponsesFamilyStreamEvent>,
) {
    let now = monotonic_now();
    attempt.stream.observe_gap(now);
    for event in &events {
        attempt.stream.observe_semantic_event(event, now);
        match event {
            ResponsesStreamEventKind::OutputTextDelta { delta, .. }
            | ResponsesStreamEventKind::RefusalDelta { delta, .. } => {
                attempt.stream.loss.assistant_text_bytes = attempt
                    .stream
                    .loss
                    .assistant_text_bytes
                    .saturating_add(delta.len() as u64);
            }
            ResponsesStreamEventKind::ReasoningTextDelta { delta, .. }
            | ResponsesStreamEventKind::ReasoningSummaryTextDelta { delta, .. } => {
                attempt.stream.loss.reasoning_bytes = attempt
                    .stream
                    .loss
                    .reasoning_bytes
                    .saturating_add(delta.len() as u64);
            }
            ResponsesStreamEventKind::OutputItemDone { .. } => {
                attempt.stream.loss.completed_items =
                    attempt.stream.loss.completed_items.saturating_add(1);
            }
            _ => {}
        }
    }
    attempt.stream.delivered |= !events.is_empty();
    delivery.deliver(events);
    emit_activity(attempt, false);
    attempt
        .core
        .observe_after_emit(delivery.visible_observation);
}

pub(super) fn emit_activity(attempt: &mut ResponsesAttempt, force: bool) {
    if let Some(activity) = attempt.stream.activity_to_emit(monotonic_now(), force)
        && let Some(observations) = &attempt.observations
    {
        let _ = observations.try_send(ResponsesObservation::Activity(activity));
    }
}

/// Closes a generation whose stream broke. A logical attempt that may retry
/// stays open for the replay; the retry loop fails it if it ends.
fn close_interrupted_stream(attempt: &mut ResponsesAttempt) {
    attempt.stream.observe_gap(monotonic_now());
    if attempt.core.interrupt_stream().is_ok() {
        attempt.stream.interrupted = true;
    } else {
        attempt.core.mark_failed();
    }
}

/// A stream that ended early is interrupted; any other stream failure is a
/// protocol failure.
pub(super) fn fail_decoded_stream(
    attempt: &mut ResponsesAttempt,
    failure: CollectorFailure,
) -> ResponsesAttemptError {
    let CollectorFailure::Stream(
        source @ (ResponsesFamilyStreamError::Truncated
        | ResponsesFamilyStreamError::MissingTerminal),
    ) = failure
    else {
        return fail_stream(attempt, failure);
    };
    close_interrupted_stream(attempt);
    ResponsesAttemptError::Stream {
        physical: attempt.physical(),
        source,
        facts: attempt.facts(),
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "owned value matches the dialect hook and caller ownership"
)]
pub(super) fn fail_stream(
    attempt: &mut ResponsesAttempt,
    failure: CollectorFailure,
) -> ResponsesAttemptError {
    let _ = attempt.core.claim_and_close_protocol_failure();
    match failure {
        CollectorFailure::Stream(source) => ResponsesAttemptError::Stream {
            physical: attempt.physical(),
            source,
            facts: attempt.facts(),
        },
        CollectorFailure::MultipleTerminals => ResponsesAttemptError::MultipleTerminals {
            physical: attempt.physical(),
            facts: attempt.facts(),
        },
    }
}

pub(super) fn fail_observation(
    attempt: &mut ResponsesAttempt,
    source: FamilyCoreError,
) -> ResponsesAttemptError {
    attempt.core.mark_failed();
    ResponsesAttemptError::Observation {
        physical: attempt.physical(),
        source,
        facts: attempt.facts(),
    }
}

pub(super) fn fail_definite_rejection(
    attempt: &mut ResponsesAttempt,
    source: FamilyCoreError,
) -> ResponsesAttemptError {
    finish_definite_rejection(attempt);
    ResponsesAttemptError::Observation {
        physical: attempt.physical(),
        source,
        facts: attempt.facts(),
    }
}

pub(super) fn finish_before_dispatch(attempt: &mut ResponsesAttempt) {
    attempt.core.mark_failed();
}

pub(super) fn finish_definite_rejection(attempt: &mut ResponsesAttempt) {
    finish_physical(attempt, PhysicalRequestOutcome::DefiniteRejection);
}

pub(super) fn finish_after_authorization(attempt: &mut ResponsesAttempt) {
    finish_physical(attempt, PhysicalRequestOutcome::AmbiguousPostSend);
}

/// Closes a failed generation. When the logical attempt may still retry it
/// stays open; the retry loop fails it if it ends.
#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain exact physical dispatch and terminal facts"
)]
fn finish_generation(
    attempt: &mut ResponsesAttempt,
    outcome: PhysicalRequestOutcome,
) -> Result<(), ResponsesAttemptError> {
    attempt
        .core
        .physical_request_finished(outcome)
        .map_err(|source| fail_observation(attempt, source))
}

pub(super) fn finish_physical(attempt: &mut ResponsesAttempt, outcome: PhysicalRequestOutcome) {
    let _ = attempt.core.physical_request_finished(outcome);
    attempt.core.mark_failed();
}

#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain exact physical dispatch and terminal facts"
)]
pub(super) fn ensure_running(attempt: &mut ResponsesAttempt) -> Result<(), ResponsesAttemptError> {
    if attempt.cancellation.is_cancelled() {
        finish_before_dispatch(attempt);
        return Err(attempt.cancelled_error());
    }
    if monotonic_now() >= attempt.deadline {
        finish_before_dispatch(attempt);
        return Err(attempt.deadline_error());
    }
    Ok(())
}

#[allow(
    clippy::result_large_err,
    reason = "closed attempt errors retain exact physical dispatch and terminal facts"
)]
pub(super) fn ensure_running_after_start(
    attempt: &mut ResponsesAttempt,
) -> Result<(), ResponsesAttemptError> {
    if attempt.cancellation.is_cancelled() {
        finish_definite_rejection(attempt);
        return Err(attempt.cancelled_error());
    }
    if monotonic_now() >= attempt.deadline {
        finish_definite_rejection(attempt);
        return Err(attempt.deadline_error());
    }
    Ok(())
}

pub(super) fn classify_status(status: StatusCode) -> ResponsesHttpStatusClass {
    match status {
        StatusCode::UNAUTHORIZED => ResponsesHttpStatusClass::Authentication,
        StatusCode::FORBIDDEN => ResponsesHttpStatusClass::Authorization,
        StatusCode::TOO_MANY_REQUESTS => ResponsesHttpStatusClass::RateLimited,
        StatusCode::PAYMENT_REQUIRED => ResponsesHttpStatusClass::Quota,
        StatusCode::PAYLOAD_TOO_LARGE => ResponsesHttpStatusClass::ContextLimit,
        status if status.is_client_error() => ResponsesHttpStatusClass::Rejected,
        status if status.is_server_error() => ResponsesHttpStatusClass::Server,
        _ => ResponsesHttpStatusClass::Unknown,
    }
}

/// The Codex subscription backend, under account load, answers HTTP 401 with
/// an `authentication_error` whose message reads
/// `authentication failed (status=503): {"error":"Too many concurrent requests"}`:
/// its upstream authentication service refused with a transient 503.
fn wraps_upstream_overload(error: &ResponsesProviderError) -> bool {
    error.kind() == Some("authentication_error")
        && error.message().is_some_and(|message| {
            message.starts_with("authentication failed (status=503)")
                && message.contains("Too many concurrent requests")
        })
}

/// Whether a raw error body is that proven wrapped overload.
///
/// Side requests share the attempt host's message check rather than a second
/// copy. Parsing uses the OpenAI-compatible policy: a body that does not
/// parse, or any other 401, is not this overload.
#[must_use]
pub(in crate::families::responses) fn body_wraps_upstream_overload(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    parse_provider_error_with_policy(
        provider_error_object(&value),
        ResponsesResponseLimits::default(),
        ResponsesProviderErrorPolicy::OpenAiCompatible,
    )
    .is_ok_and(|error| wraps_upstream_overload(&error))
}

/// The status a refusal is retried and recorded as: a wrapped overload is the
/// upstream `503` it names.
pub(super) fn refusal_status(status: StatusCode, class: ResponsesHttpStatusClass) -> StatusCode {
    if class == ResponsesHttpStatusClass::WrappedOverload {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        status
    }
}

/// A `401` is the provider's authentication rejection, and `429`, `503`
/// and `529` refuse the request before acceptance; every other status may
/// follow work the provider started.
pub(super) fn status_outcome(status: StatusCode) -> PhysicalRequestOutcome {
    if status == StatusCode::UNAUTHORIZED
        || RetryPolicy::status_failure_point(status.as_u16()) == Some(FailurePoint::Refused)
    {
        PhysicalRequestOutcome::DefiniteRejection
    } else {
        PhysicalRequestOutcome::AmbiguousPostSend
    }
}

pub(super) fn response_request_id(
    headers: &crate::transport::Headers,
    name: Option<&HeaderName>,
) -> Result<Option<ModelProviderRequestId>, ()> {
    let Some(name) = name else {
        return Ok(None);
    };
    let mut values = headers
        .iter()
        .filter_map(|(candidate, value)| (candidate == name).then_some(value));
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let value = value.to_str().map_err(|_| ())?;
    ModelProviderRequestId::new(value).map(Some).map_err(|_| ())
}

pub(super) fn is_event_stream(headers: &crate::transport::Headers, allow_missing: bool) -> bool {
    headers
        .get(&HeaderName::from_static("content-type"))
        .and_then(|value| value.to_str().ok())
        .map_or(allow_missing, |value| {
            value
                .split(';')
                .next()
                .map(str::trim)
                .is_some_and(|media| media.eq_ignore_ascii_case("text/event-stream"))
        })
}

fn output_item_is_answer(item: &ResponsesOutputItem) -> bool {
    match item {
        ResponsesOutputItem::FunctionCall { .. } | ResponsesOutputItem::CustomToolCall { .. } => {
            true
        }
        ResponsesOutputItem::Message { content, .. } => content.iter().any(|part| {
            matches!(
                part,
                ResponsesContentPart::OutputText { .. } | ResponsesContentPart::Refusal { .. }
            )
        }),
        _ => false,
    }
}

pub(super) fn event_starts_visible_output(event: &ResponsesFamilyStreamEvent) -> bool {
    match event {
        ResponsesStreamEventKind::OutputItemAdded { item, .. }
        | ResponsesStreamEventKind::OutputItemDone { item, .. } => output_item_is_answer(item),
        ResponsesStreamEventKind::ContentPartAdded { part, .. }
        | ResponsesStreamEventKind::ContentPartDone { part, .. } => matches!(
            part.get("type").and_then(serde_json::Value::as_str),
            Some("output_text" | "refusal")
        ),
        ResponsesStreamEventKind::OutputTextDelta { .. }
        | ResponsesStreamEventKind::RefusalDelta { .. }
        | ResponsesStreamEventKind::FunctionCallArgumentsDelta { .. }
        | ResponsesStreamEventKind::CustomToolCallInputDelta { .. } => true,
        _ => false,
    }
}

pub(super) fn event_is_visible(event: &ResponsesFamilyStreamEvent) -> bool {
    !matches!(
        event,
        ResponsesStreamEventKind::ResponseCreated { .. }
            | ResponsesStreamEventKind::ResponseInProgress { .. }
            | ResponsesStreamEventKind::Opaque { .. }
            | ResponsesStreamEventKind::Unknown { .. }
    )
}
