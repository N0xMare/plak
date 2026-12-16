//! Shared OpenRouter Chat and Messages preparation, delivery and error policy.

use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroU32;
use std::task::Poll;

use crate::exchange::attempt::{
    ExchangeBreak, FailureRisk, PhysicalRequestOutcome, ProviderRefusal, TerminalFacts,
};
use crate::exchange::family::{
    FamilyAttemptError, FamilyAttemptEventReceiver, FamilyAttemptProtocolError, FamilyWire,
};
use crate::transport::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use futures_util::{Stream, StreamExt};
use plakous_model::{
    CompiledProviderConfiguration, CountObservation, Digest, DigestDomain, ModelDiagnostic,
    ModelError, ModelErrorContext, ModelErrorKind, ModelErrorPhase, ModelEvent, ModelHttpStatus,
    ModelPreparationContext, ModelPreparationError, ModelPreparationErrorKind, ModelRetryRisk,
    ModelRetryability, PreparedCacheUse, PreparedCallRecord, PreparedModelProjection,
    PreparedOutputLimit, PreparedTokenProjection, ProtocolId, ResolvedModelDescriptor,
    RuntimeModelAuthorityError, ValidatedRequestPlan,
};

use crate::openrouter::{OpenRouterChatRouteIdentity, OpenRouterKeyGeneration};

pub(in crate::openrouter) struct GatewayExecution {
    pub(in crate::openrouter) client: crate::exchange::family::Client,
    pub(in crate::openrouter) origin: crate::transport::Origin,
    pub(in crate::openrouter) clock: std::sync::Arc<dyn plakous_model::Clock>,
    pub(in crate::openrouter) timeout: std::time::Duration,
    pub(in crate::openrouter) error_bytes: usize,
    pub(in crate::openrouter) event_capacity: usize,
    pub(in crate::openrouter) turn_rooted: bool,
}

pub(in crate::openrouter) fn prepare_model_call<W, H>(
    record: PreparedCallRecord,
    descriptor: ResolvedModelDescriptor,
    execution: GatewayExecution,
    operation: crate::exchange::family::PreparedFamilyHttpOperation<W>,
    hooks: H,
    redispatch: Option<crate::exchange::family::FamilyRedispatchFn<W, H>>,
    diagnostics: VecDeque<ModelDiagnostic>,
) -> plakous_model::PreparedModelCall
where
    W: GatewayWire + Unpin,
    H: crate::exchange::family::FamilyHttpHooks<W>,
{
    use crate::exchange::family::{FamilyAttempt, FamilyHttpAttemptService, call_family_operation};
    plakous_model::PreparedModelCall::new(record, move |call_context| {
        Box::pin(async move {
            let capacity = std::num::NonZeroUsize::new(execution.event_capacity)
                .unwrap_or(std::num::NonZeroUsize::MIN);
            let (attempt, receiver) = FamilyAttempt::<W>::with_event_channel(
                operation.binding().clone(),
                call_context,
                capacity,
            );
            let mut service = FamilyHttpAttemptService::new(
                execution.client,
                execution.origin,
                operation,
                hooks,
                execution.clock,
                std::sync::Arc::new(plakous_model::SystemIdGenerator),
                execution.timeout,
                execution.error_bytes,
                execution.turn_rooted,
            );
            if let Some(redispatch) = redispatch {
                service = service.with_retry(redispatch);
            }
            let operation = async move {
                call_family_operation(&mut service, attempt)
                    .await
                    .map(|_| ())
            };
            Ok(
                Box::pin(joined_stream(descriptor, diagnostics, operation, receiver))
                    as plakous_model::ModelStream,
            )
        })
    })
}

pub(in crate::openrouter) fn valid_transport_bounds(
    timeout: std::time::Duration,
    capacity: usize,
    error_bytes: usize,
) -> bool {
    !timeout.is_zero() && capacity != 0 && error_bytes != 0
}

pub(in crate::openrouter) fn runtime_authority(
    descriptor: &ResolvedModelDescriptor,
    identity: &OpenRouterChatRouteIdentity,
    grant: &OpenRouterKeyGeneration,
    checked_at: plakous_model::Timestamp,
    expires_at: plakous_model::Timestamp,
) -> Result<plakous_model::RuntimeModelAuthority, RuntimeModelAuthorityError> {
    plakous_model::RuntimeModelAuthority::new(
        descriptor,
        identity.account_binding(),
        identity.credential_authority_binding(),
        grant.generation_number(),
        checked_at,
        Some(expires_at),
    )
}

pub(in crate::openrouter) fn gateway_capabilities(
    evidence: &crate::openrouter::OpenRouterChatModelEvidence,
    provenance: plakous_model::FactProvenance,
    constraint: &str,
) -> plakous_model::CapabilitySet {
    use plakous_model::{
        Capability, CapabilityConstraints, CapabilitySet, FeatureSupport, Support,
    };
    let constraints = CapabilityConstraints::new(None, Some(constraint.to_owned()));
    let mut features = [
        Capability::Streaming,
        Capability::Tools,
        Capability::Reasoning,
    ]
    .into_iter()
    .map(|capability| {
        (
            capability,
            FeatureSupport::new(Support::Native, constraints.clone(), provenance),
        )
    })
    .collect::<std::collections::BTreeMap<_, _>>();
    if let Some(image) = crate::openrouter::chat::image_input_fact(evidence) {
        features.insert(Capability::ImageInput, image);
    }
    CapabilitySet::new(features, std::collections::BTreeMap::new())
}

pub(in crate::openrouter) fn compile_configuration(
    selected: plakous_model::SelectedProviderConfiguration,
    descriptor: &ResolvedModelDescriptor,
    implementation: plakous_model::ModelImplementationIdentity,
    authority: plakous_model::ResolvedProviderAuthorityBinding,
    policy: plakous_model::FamilyPolicyEnvelope,
) -> Result<CompiledProviderConfiguration, plakous_model::ProviderConfigurationError> {
    let effective = plakous_model::EffectiveProviderConfiguration::compile(
        &selected,
        descriptor.clone(),
        implementation,
        authority,
        selected.behavior().clone(),
        policy,
    )?;
    CompiledProviderConfiguration::new(selected, effective)
}

#[derive(Clone)]
pub(in crate::openrouter) struct GatewayErrorMetadata {
    status: u16,
    retry_after: Option<std::time::Duration>,
}
impl GatewayErrorMetadata {
    pub(in crate::openrouter) const fn status(&self) -> u16 {
        self.status
    }
    pub(super) fn classify<W: FamilyWire>(
        self,
        message: String,
        body: &[u8],
    ) -> FamilyAttemptProtocolError<W> {
        let mut error = with_status(FamilyAttemptProtocolError::new(message), self.status);
        if let Some(advice) = self.retry_after.and_then(retry_delay) {
            error = error.with_retry_after(advice);
        }
        if body_reports_context_overflow(body) {
            error = error.with_context_overflow();
        }
        error
    }
}

// A status named in the accepted stream carries the same refusal as an HTTP head.
pub(super) fn with_status<W: FamilyWire>(
    mut error: FamilyAttemptProtocolError<W>,
    status: u16,
) -> FamilyAttemptProtocolError<W> {
    if let Ok(status) = ModelHttpStatus::new(status) {
        error = error.with_http_status(status);
    }
    if let Some(refusal) = ProviderRefusal::from_http_status(status) {
        error = error.with_refusal(refusal);
    }
    error
}

pub(super) fn transport_failure<W: FamilyWire>(
    failure: crate::transport::Failure,
) -> FamilyAttemptProtocolError<W> {
    let cause = crate::exchange::network_failure(failure).map_or_else(
        || "network exchange failed".to_owned(),
        |cause| cause.to_string(),
    );
    let error = FamilyAttemptProtocolError::new(format!(
        "OpenRouter {} transport failed: {cause}",
        W::NAME
    ))
    .with_detail(failure.to_string());
    match failure.kind() {
        crate::transport::ErrorKind::DeadlineExceeded => {
            error.with_refusal(ProviderRefusal::Deadline)
        }
        _ => error,
    }
}

/// Saturate provider advice at the representable 24 h, before retry's 60 s clamp.
pub(in crate::openrouter) fn retry_delay(
    advice: std::time::Duration,
) -> Option<plakous_model::ModelRetryDelay> {
    let millis = u64::try_from(advice.as_millis())
        .unwrap_or(u64::MAX)
        .min(plakous_model::ModelRetryDelay::MAX_MILLIS);
    plakous_model::ModelRetryDelay::from_millis(millis).ok()
}

pub(in crate::openrouter) fn classify_response_head<W: FamilyWire>(
    response: &crate::exchange::family::Response,
    request_id: impl FnOnce() -> Result<
        Option<plakous_model::ModelProviderRequestId>,
        FamilyAttemptProtocolError<W>,
    >,
) -> Result<
    crate::exchange::family::FamilyHttpResponseHead<GatewayErrorMetadata>,
    FamilyAttemptProtocolError<W>,
> {
    use crate::exchange::family::{FamilyHttpErrorHead, FamilyHttpResponseHead};
    let status = response.status();
    if status != StatusCode::OK {
        return Ok(FamilyHttpResponseHead::Error(FamilyHttpErrorHead {
            metadata: GatewayErrorMetadata {
                status: status.as_u16(),
                retry_after: response
                    .headers()
                    .get(&HeaderName::from_static("retry-after"))
                    .and_then(|value| value.to_str().ok())
                    .and_then(crate::exchange::attempt::retry_after_seconds),
            },
            outcome: post_send_status_outcome(status),
            provider_accepted: false,
        }));
    }
    let content_type = response
        .headers()
        .get(&HeaderName::from_static("content-type"))
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !is_sse_content_type(content_type) {
        return Err(FamilyAttemptProtocolError::new(format!(
            "OpenRouter {} success was not an SSE response",
            W::NAME
        )));
    }
    Ok(request_id()?.map_or(
        FamilyHttpResponseHead::StreamWithoutRequestId,
        FamilyHttpResponseHead::Stream,
    ))
}

/// The labels and revisions one wire's prepared projection carries.
pub(in crate::openrouter) struct WireProjection {
    /// The wire name in rejection messages: `Chat` or `Messages`.
    pub(in crate::openrouter) label: &'static str,
    /// The domain prefix of the wire digest.
    pub(in crate::openrouter) wire_domain: &'static [u8],
    pub(in crate::openrouter) family_id: &'static str,
    pub(in crate::openrouter) lowering_revision: &'static str,
    pub(in crate::openrouter) projection_revision: &'static str,
    pub(in crate::openrouter) accounting_revision: &'static str,
}

impl WireProjection {
    pub(in crate::openrouter) fn prepare_http<W: FamilyWire>(
        target: Digest,
        plan: &ValidatedRequestPlan,
        operation: Digest,
        replay: crate::exchange::attempt::ReplaySafety,
        body: &[u8],
        stream: W::StreamBinding,
    ) -> crate::exchange::family::PreparedFamilyHttpOperation<W> {
        use crate::exchange::family::{FamilyOperationBinding, PreparedFamilyHttpOperation};
        PreparedFamilyHttpOperation::new(
            FamilyOperationBinding::new(target, plan.digest(), operation, replay),
            std::sync::Arc::<[u8]>::from(body),
            stream,
        )
    }
    /// Admits a plan to this wire's compiled configuration: its descriptor
    /// binding, its selected and effective identities, its behavior, its plan
    /// admission and the preparation authority.
    pub(in crate::openrouter) fn admit_plan(
        &self,
        descriptor: &ResolvedModelDescriptor,
        configuration: &CompiledProviderConfiguration,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
    ) -> Result<(), ModelPreparationError> {
        descriptor.validate_plan_binding(plan)?;
        if plan.request().selected_provider_configuration_id() != configuration.selected_identity()
            || plan.request().effective_provider_configuration_id()
                != configuration.effective_identity()
            || !crate::openrouter::execution::request_matches_configuration(
                plan.request(),
                configuration.selected().behavior(),
            )
        {
            return Err(rejection(
                ModelPreparationErrorKind::InvalidConfiguration,
                format!("OpenRouter {} request configuration is foreign", self.label),
            ));
        }
        descriptor.validate_plan_admission(plan.request(), plan)?;
        context
            .authority()
            .validate(descriptor, context.prepared_at())?;
        Ok(())
    }

    /// Admits the route the preparation authority names and returns the
    /// configuration's enforced output bound.
    pub(in crate::openrouter) fn admit_route(
        &self,
        identity: &OpenRouterChatRouteIdentity,
        configuration: &CompiledProviderConfiguration,
        context: &ModelPreparationContext,
    ) -> Result<NonZeroU32, ModelPreparationError> {
        if context.authority().account_binding() != identity.account_binding()
            || context.authority().credential_authority_binding()
                != identity.credential_authority_binding()
        {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        configuration
            .selected()
            .behavior()
            .output_bound
            .bound()
            .ok_or_else(|| {
                rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    format!(
                        "OpenRouter {} requires an enforced output bound",
                        self.label
                    ),
                )
            })
    }

    /// Measures one lowered body and seals its prepared-call record.
    pub(in crate::openrouter) fn prepare_record(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        body: &[u8],
        output_bound: NonZeroU32,
    ) -> Result<PreparedCallRecord, ModelPreparationError> {
        let wire_digest = Digest::sha256(DigestDomain::Blob, 1, &[self.wire_domain, body])
            .map_err(|_| {
                rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    format!("OpenRouter {} wire identity failed", self.label),
                )
            })?;
        let wire_size = u64::try_from(body.len()).map_err(|_| {
            rejection(
                ModelPreparationErrorKind::ResourceLimit,
                format!("OpenRouter {} request is too large", self.label),
            )
        })?;
        let observation = descriptor
            .context_contract()
            .and_then(|contract| contract.measurements().first())
            .map(|certificate| {
                CountObservation::new(
                    certificate.certificate_id(),
                    certificate.revision(),
                    wire_size,
                )
            })
            .transpose()
            .map_err(|_| {
                rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    format!("OpenRouter {} context observation is invalid", self.label),
                )
            })?;
        let token_projection = PreparedTokenProjection::new(wire_digest, wire_size, observation)?
            .with_wire_analysis(
            body,
            Some(plakous_model::CONSERVATIVE_IMAGE_MAX_TOKENS),
            context,
        )?;
        let output_limit = PreparedOutputLimit::enforced_wire_maximum(
            output_bound,
            "max_tokens",
            wire_digest,
            self.lowering_revision,
        )?;
        let projection = PreparedModelProjection::new(
            descriptor,
            plan,
            context,
            ProtocolId::new(self.family_id).map_err(|_| {
                rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    format!("{} family identity is invalid", self.label),
                )
            })?,
            self.lowering_revision,
            self.projection_revision,
            self.accounting_revision,
            wire_digest,
            wire_size,
            token_projection,
            context
                .cache_affinity()
                .map_or(PreparedCacheUse::None, |affinity| {
                    PreparedCacheUse::RuntimeAffinity {
                        affinity: affinity.identity(),
                    }
                }),
            Some(output_limit),
        )?;
        PreparedCallRecord::for_prepared(descriptor, plan, projection, context)
    }
}

pub(in crate::openrouter) fn rejection(
    kind: ModelPreparationErrorKind,
    message: impl AsRef<str>,
) -> ModelPreparationError {
    ModelPreparationError::rejected(kind, message)
}

pub(super) trait GatewayWire: FamilyWire {
    const INITIAL_401_IS_AUTH: bool;
    fn observation_error(
        descriptor: &ResolvedModelDescriptor,
        error: &FamilyAttemptProtocolError<Self>,
    ) -> ModelError;
}

impl GatewayWire for crate::families::chat_completions::ChatWire {
    const INITIAL_401_IS_AUTH: bool = true;
    fn observation_error(
        descriptor: &ResolvedModelDescriptor,
        error: &FamilyAttemptProtocolError<Self>,
    ) -> ModelError {
        let facts = error.terminal_facts();
        operation_error(
            descriptor,
            protocol_kind(error, facts),
            facts,
            error.http_status(),
            format!("OpenRouter Chat protocol failed: {error}"),
        )
    }
}

impl GatewayWire for crate::families::messages::MessagesWire {
    const INITIAL_401_IS_AUTH: bool = false;
    fn observation_error(
        _: &ResolvedModelDescriptor,
        error: &FamilyAttemptProtocolError<Self>,
    ) -> ModelError {
        let kind = match error.exchange_break() {
            ExchangeBreak::Transport => ModelErrorKind::Transport,
            ExchangeBreak::Protocol => ModelErrorKind::Protocol,
        };
        ModelError::new(
            kind,
            format!("OpenRouter Messages protocol failed: {error}"),
        )
    }
}

pub(super) fn joined_stream<W: GatewayWire>(
    descriptor: ResolvedModelDescriptor,
    mut diagnostics: VecDeque<ModelDiagnostic>,
    operation: impl Future<Output = Result<(), FamilyAttemptError<W>>>,
    mut receiver: FamilyAttemptEventReceiver<W>,
) -> impl Stream<Item = Result<ModelEvent, ModelError>> {
    let mut operation = Box::pin(operation);
    let mut observation_error = None;
    let mut terminal = Poll::Pending;
    let mut finished = false;
    futures_util::stream::poll_fn(move |cx| {
        if finished {
            return Poll::Ready(None);
        }
        if let Some(diagnostic) = diagnostics.pop_front() {
            return Poll::Ready(Some(Ok(ModelEvent::Diagnostic(diagnostic))));
        }
        // Polling the operation can enqueue a prefix and its error together.
        // Drain both before publishing the operation's fact-bearing terminal.
        for after_poll in [false, true] {
            while let Poll::Ready(Some(event)) = receiver.poll_next_unpin(cx) {
                match event {
                    Ok(event) => return Poll::Ready(Some(Ok(event))),
                    Err(error) => observation_error = Some(error),
                }
            }
            if terminal.is_ready() || after_poll {
                break;
            }
            terminal = operation.as_mut().poll(cx);
        }
        let Poll::Ready(result) = &terminal else {
            return Poll::Pending;
        };
        finished = true;
        let error = match result {
            Err(error) => Some(model_error(&descriptor, error)),
            Ok(()) => observation_error
                .as_ref()
                .map(|error| W::observation_error(&descriptor, error)),
        };
        Poll::Ready(error.map(Err))
    })
}

// OpenRouter commits HTTP 200 before upstream refusals. Acceptance alone
// creates duplicate billing risk, not an unknown hosted effect.
fn protocol_kind<W: FamilyWire>(
    error: &FamilyAttemptProtocolError<W>,
    facts: Option<TerminalFacts>,
) -> ModelErrorKind {
    if facts.is_some_and(TerminalFacts::hosted_effects_possible) {
        return ModelErrorKind::OutcomeUnknown;
    }
    match error.refusal() {
        _ if error.usage_limit() => ModelErrorKind::QuotaExceeded,
        _ if error.context_overflow() => ModelErrorKind::ContextLimit,
        Some(ProviderRefusal::RateLimit) => ModelErrorKind::RateLimited,
        Some(ProviderRefusal::Overloaded) => ModelErrorKind::Unavailable,
        Some(ProviderRefusal::Deadline) => ModelErrorKind::Timeout,
        None => match error.exchange_break() {
            ExchangeBreak::Transport => ModelErrorKind::Transport,
            ExchangeBreak::Protocol => ModelErrorKind::Protocol,
        },
    }
}

pub(super) fn model_error<W: GatewayWire>(
    descriptor: &ResolvedModelDescriptor,
    error: &FamilyAttemptError<W>,
) -> ModelError {
    let facts = error.facts();
    let kind = match error {
        FamilyAttemptError::Cancelled { .. } => ModelErrorKind::Cancelled,
        FamilyAttemptError::Unavailable => ModelErrorKind::Unavailable,
        _ if W::INITIAL_401_IS_AUTH
            && error.http_status().map(ModelHttpStatus::get) == Some(401)
            && facts.is_some_and(|facts| facts.failure_risk() == FailureRisk::None) =>
        {
            ModelErrorKind::Authentication
        }
        FamilyAttemptError::Protocol { source, .. } => protocol_kind(source, facts),
        _ if facts.is_some_and(TerminalFacts::hosted_effects_possible) => {
            ModelErrorKind::OutcomeUnknown
        }
        _ => ModelErrorKind::Protocol,
    };
    let model_error = operation_error(
        descriptor,
        kind,
        facts,
        error.http_status(),
        format!("OpenRouter {} operation failed: {error}", W::NAME),
    )
    .with_attempt_summary(facts.map_or_else(String::new, |facts| facts.summary().to_string()));
    if let FamilyAttemptError::Protocol { source, .. } = error
        && let Some(detail) = source.detail()
    {
        return model_error.with_source(detail);
    }
    model_error
}

fn operation_error(
    descriptor: &ResolvedModelDescriptor,
    kind: ModelErrorKind,
    facts: Option<TerminalFacts>,
    http_status: Option<ModelHttpStatus>,
    message: String,
) -> ModelError {
    let retryability = match (kind, facts.map(TerminalFacts::failure_risk)) {
        (ModelErrorKind::Cancelled, _) | (_, None | Some(FailureRisk::None)) => {
            ModelRetryability::Permanent
        }
        (_, Some(FailureRisk::DuplicateInferenceOrBilling)) => ModelRetryability::Unsafe {
            risk: ModelRetryRisk::DuplicateInferenceOrBilling,
        },
        (_, Some(FailureRisk::HostedEffect)) => ModelRetryability::Unsafe {
            risk: ModelRetryRisk::ProviderHostedEffect,
        },
    };
    ModelErrorContext::new(
        descriptor.protocol().clone(),
        descriptor.route().clone(),
        descriptor.requested_model().clone(),
        ModelErrorPhase::Terminal,
        retryability,
    )
    .map(|context| match http_status {
        Some(status) => context.with_http_status(status),
        None => context,
    })
    .and_then(|context| ModelError::contextual(kind, message.clone(), context))
    .unwrap_or_else(|_| ModelError::new(kind, message))
}

/// Whether an OpenRouter error body names a context-window overflow, in its
/// own message, the upstream's raw message, or its code.
pub(in crate::openrouter) fn body_reports_context_overflow(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = value
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str);
    ["/error/message", "/error/metadata/raw", "/message"]
        .into_iter()
        .filter_map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_str))
        .chain(std::iter::once(""))
        .any(|message| plakous_model::provider_rejection_is_context_overflow(code, message))
}

pub(in crate::openrouter) fn is_sse_content_type(value: &str) -> bool {
    value
        .split_once(';')
        .map_or(value, |(media_type, _)| media_type)
        .trim()
        .eq_ignore_ascii_case("text/event-stream")
}

/// Classifies a non-200 head on every OpenRouter wire.
pub(in crate::openrouter) fn post_send_status_outcome(
    status: StatusCode,
) -> PhysicalRequestOutcome {
    // OpenRouter commits HTTP 200 at provider acceptance. Later policy or
    // rate-limit errors are carried inside that stream, not initial 403/429,
    // and an initial 401 is the gateway refusing the credential itself before
    // acceptance. A 503 (no provider available) or 529 is a refusal before
    // any upstream took the request.
    if matches!(status.as_u16(), 401 | 403 | 429 | 503 | 529) {
        PhysicalRequestOutcome::DefiniteRejection
    } else {
        PhysicalRequestOutcome::AmbiguousPostSend
    }
}

pub(super) fn stream_headers(
    identity: &OpenRouterChatRouteIdentity,
    authorization: HeaderValue,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("text/event-stream"));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("authorization", authorization);
    if let Some(attribution) = identity.attribution() {
        headers.insert(
            HeaderName::from_static("http-referer"),
            HeaderValue::from_static(attribution.referer()),
        );
        headers.insert(
            HeaderName::from_static("x-openrouter-title"),
            HeaderValue::from_static(attribution.title()),
        );
        headers.insert(
            HeaderName::from_static("x-openrouter-categories"),
            HeaderValue::from_static(crate::openrouter::OpenRouterAttribution::CATEGORY),
        );
    }
    headers
}

#[cfg(test)]
mod tests;
