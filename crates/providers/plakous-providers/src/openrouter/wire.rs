//! Shared OpenRouter Chat and Messages preparation, delivery and error policy.

use std::collections::VecDeque;

use std::num::NonZeroU32;

use crate::exchange::attempt::{
    ExchangeBreak, FailureRisk, PhysicalRequestOutcome, ProviderRefusal, TerminalFacts,
};
use crate::exchange::family::{FamilyAttemptError, FamilyAttemptProtocolError, FamilyWire};
use crate::transport::{HeaderMap, HeaderName, HeaderValue, StatusCode};
#[cfg(test)]
use futures_util::StreamExt;
use plakous_model::{
    CompiledProviderConfiguration, Digest, ModelDiagnostic, ModelError, ModelErrorContext,
    ModelErrorKind, ModelErrorPhase, ModelHttpStatus, ModelPreparationContext,
    ModelPreparationError, ModelPreparationErrorKind, ModelRetryRisk, ModelRetryability,
    ResolvedModelDescriptor, RuntimeModelAuthorityError, ValidatedRequestPlan,
};

use crate::exchange::model::{canonical::Model, stream};
use crate::openrouter::{OpenRouterChatRouteIdentity, OpenRouterKeyGeneration};
use std::sync::Arc;

/// HTTP bounds and the selected family's decoder limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HttpConfig<S> {
    /// Per-exchange timeout up to the response head.
    pub operation_timeout: std::time::Duration,
    /// Bounded model-event channel capacity.
    pub event_channel_capacity: usize,
    /// Bounded provider error body size.
    pub maximum_error_body_bytes: usize,
    /// Family-specific SSE bounds.
    pub stream_limits: S,
}

impl<S: Default> Default for HttpConfig<S> {
    fn default() -> Self {
        Self {
            operation_timeout: std::time::Duration::from_secs(300),
            event_channel_capacity: 64,
            maximum_error_body_bytes: 64 * 1024,
            stream_limits: S::default(),
        }
    }
}

pub struct Gateway<T, S> {
    pub(super) target: T,
    pub(super) config: HttpConfig<S>,
    pub(super) generation: OpenRouterKeyGeneration,
}

#[derive(Clone)]
pub(super) struct Hooks<T> {
    pub(super) target: T,
    pub(super) generation: OpenRouterKeyGeneration,
    pub(super) clock: Arc<dyn plakous_model::Clock>,
}

// Chat and Messages must prepare the credential custodian before checking
// the target. Responses uses its own dispatch preflight instead.
macro_rules! gateway_authority {
    ($error:ident, $label:literal) => {
        const FOREIGN: &'static str = concat!($label, " request configuration is foreign");
        const GENERATION_CHANGED: Option<&'static str> =
            Some(concat!($label, " credential generation changed"));
        const MATCHES: fn(&plakous_model::ModelRequest, &ProviderBehaviorConfiguration) -> bool =
            $crate::openrouter::execution::request_matches_configuration;
        #[cfg(not(target_arch = "wasm32"))]
        fn probe_origin(&self) -> Option<Origin> {
            Origin::parse(self.route.target.route.identity().origin().as_str()).ok()
        }
        async fn prepare_authority(&self) -> Result<(), RuntimeModelAuthorityError> {
            self.route.target.route.prepare_authority().await
        }
        fn revalidate(
            &self,
            checked_at: Timestamp,
        ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
            self.route
                .target
                .runtime_authority(checked_at)
                .map_err(|error| match error {
                    $error::StaleEvidence => RuntimeModelAuthorityError::Stale,
                    $error::Authentication(_) => RuntimeModelAuthorityError::Unavailable,
                    _ => RuntimeModelAuthorityError::ForeignAuthority,
                })
        }
    };
}
pub(super) use gateway_authority;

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
pub(in crate::openrouter) struct GatewayProjection {
    /// The wire name in rejection messages: `Chat` or `Messages`.
    pub(in crate::openrouter) label: &'static str,
    pub(super) wire_domain: &'static [u8],
    pub(super) wire: crate::exchange::model::WireProjection,
}

impl GatewayProjection {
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
            Arc::<[u8]>::from(body),
            stream,
        )
    }
    pub(super) fn output_bound(
        &self,
        configuration: &CompiledProviderConfiguration,
    ) -> Result<NonZeroU32, ModelPreparationError> {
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
    pub(super) fn prepare<T: Clone, S, W: GatewayWire + Unpin>(
        &self,
        model: &Model<Gateway<T, S>>,
        identity: &OpenRouterChatRouteIdentity,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        output: NonZeroU32,
        operation: crate::exchange::family::PreparedFamilyHttpOperation<W>,
        redispatch: Option<crate::exchange::family::FamilyRedispatchFn<W, Hooks<T>>>,
        diagnostics: VecDeque<ModelDiagnostic>,
    ) -> Result<plakous_model::PreparedModelCall, ModelPreparationError>
    where
        Hooks<T>: crate::exchange::family::FamilyHttpHooks<W>,
    {
        let record = self.wire.record(
            model.descriptor(),
            plan,
            context,
            operation.body(),
            self.wire_domain,
            output,
            crate::families::responses::model::cache_use(None, context.cache_affinity()),
            None,
            ModelPreparationError::from,
        )?;
        let origin = crate::transport::Origin::parse(identity.origin().as_str()).map_err(|_| {
            rejection(
                ModelPreparationErrorKind::InvalidConfiguration,
                format!("OpenRouter {} origin is invalid", self.label),
            )
        })?;
        let config = &model.route.config;
        let execution = stream::Execution {
            client: model.client.clone(),
            origin,
            clock: Arc::clone(&model.clock),
            timeout: config.operation_timeout,
            error_bytes: config.maximum_error_body_bytes,
            event_capacity: config.event_channel_capacity,
            turn_rooted: matches!(
                plan.request().metadata().root(),
                plakous_model::ModelOperationRoot::Turn(_)
            ),
        };
        let hooks = Hooks {
            target: model.route.target.clone(),
            clock: Arc::clone(&model.clock),
            generation: model.route.generation.clone(),
        };
        Ok(stream::prepare_model_call(
            errors(),
            record,
            model.descriptor().clone(),
            execution,
            operation,
            hooks,
            redispatch,
            diagnostics,
        ))
    }
}

pub(super) fn errors<W: GatewayWire>() -> stream::Errors<W> {
    stream::Errors {
        attempt: model_error,
        observation: W::observation_error,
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
