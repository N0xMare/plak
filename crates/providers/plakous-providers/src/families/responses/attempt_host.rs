//! Closed admitted physical-attempt host for the Responses family.
//!
//! Responses binds the request and projects the raw SSE terminal. The shared
//! exchange host drives physical generations. Dialects supply immutable data,
//! an asynchronous credential/route preflight and a synchronous revalidation
//! fence.

use crate::exchange::family::{Client, ResponseBody};
use crate::exchange::time::Instant;
use std::fmt;
use std::future::Future;
#[cfg(test)]
use std::future::poll_fn;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::exchange::attempt::{
    AdmissionFirstFuture, AttemptBinding, AuthReservationMask, FailurePoint, FamilyAttemptCore,
    FamilyCoreError, LedgerPolicy, LifecycleLedgerAdmission, PhysicalRequestBinding,
    PhysicalRequestOutcome, ReplaySafety, RetryPolicy, TerminalFacts, retry_after_seconds,
};
use crate::exchange::family::{FamilyExchange, RetryDelivery};
use crate::families::responses::{
    ResponsesSemanticRevisions, ResponsesStorageMode, ResponsesStreamLimits,
};
use crate::transport::{
    Bytes, CancellationToken as HttpCancellationToken, ErrorKind as HttpErrorKind,
    Failure as HttpFailure, HeaderName, Request, StatusCode,
};
pub use authority::{
    ResponsesAccountSlot, ResponsesAuthSlot, ResponsesAuthSlots, ResponsesCredentialAuthority,
    ResponsesHeaderBinding,
};
use authority::{header_name_requires_secret, validate_auth_slots, validate_header_authority};
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::families::responses) use dispatch::body_wraps_upstream_overload;
#[cfg(test)]
use dispatch::{
    CollectorFailure, ObservationDelivery, RawTerminal, StreamCollector, classify_status,
    in_band_refusal, status_outcome,
};
use dispatch::{admit_attempt, event_starts_visible_output};
use family::ResponsesExchange;
use identity::{
    authority_target, dialect_execution_identity, host_behavior_identity, inspect_serialized_body,
    lowered_replay_safety, physical_request_digest, prepared_wire_digest, request_body_digest,
    target_identity,
};
use plakous_model::{
    AttemptId, CancellationToken, Digest, DigestDomain, ModelOperationRoot, ModelProviderRequestId,
    ModelRequest, ModelRetry, ModelTransportFault, ProcessingTierDisposition,
    ResolvedModelDescriptor,
};
#[cfg(test)]
use plakous_model::{ModelRetryCause, ModelRetryDeclineReason as Decline};
use tokio::sync::mpsc;

use crate::families::responses::CredentialGenerationFingerprint;
use crate::families::responses::project_host::{
    ResponsesProjectError, ResponsesProviderRequestBinding, ResponsesReplayProjection,
    ResponsesTerminalProjection, project_terminal_response_with_model_binding,
};
use crate::families::responses::request_host::{
    LoweredResponsesRequest, ResponsesPrefixBinding, ResponsesReplayContext,
    ResponsesRequestAuthority, ResponsesRequestConfig, ResponsesRequestError,
    ResponsesRequestPolicy, ResponsesRouterPolicy, ResponsesStoragePolicy, lower_responses_request,
    validate_authority_for_config,
};
use crate::families::responses::response_host::{
    ResponsesContentPart, ResponsesOutputItem, ResponsesProviderError, ResponsesProviderErrorClass,
    ResponsesProviderErrorPolicy, ResponsesResponse, ResponsesResponseLimits,
    parse_provider_error_with_policy, parse_unique_json_value, provider_error_object,
};
use crate::families::responses::stream_host::{
    ResponsesFamilySseDecoder, ResponsesFamilyStreamError, ResponsesFamilyStreamEvent,
    ResponsesStreamDialectData, ResponsesStreamEventKind,
};
use crate::families::responses::wire_accounting::{
    ResponsesWireOccurrenceCounts, inspect_wire_occurrences,
};

mod error;

pub use error::{ResponsesAttemptBuildError, ResponsesAttemptError, ResponsesHttpStatusClass};

mod authority;
mod dispatch;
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
pub(super) use dispatch::decode_journal;
mod family;
mod identity;

const REQUEST_DIGEST_REVISION: u32 = 2;
const PREPARED_WIRE_DIGEST_REVISION: u32 = 1;
const TERMINAL_RESPONSE_DIGEST_REVISION: u32 = 2;
const ATTEMPT_DIALECT_IDENTITY_REVISION: u32 = 3;
const HOST_BEHAVIOR_IDENTITY_REVISION: u32 = 14;
const ATTEMPT_TARGET_IDENTITY_REVISION: u32 = 2;

/// Exact non-secret target authority owned by one Responses attempt service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesAttemptTarget(Digest);

impl ResponsesAttemptTarget {
    /// Derives the route/account/model/revision authority admitted by a service.
    ///
    /// # Errors
    ///
    /// Rejects invalid account or descriptor binding identity.
    pub fn from_admitted_target(
        descriptor: &ResolvedModelDescriptor,
        account: Digest,
        revisions: ResponsesSemanticRevisions,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        if account.domain() != DigestDomain::ModelBinding {
            return Err(ResponsesAttemptBuildError::Binding);
        }
        let semantic_model = descriptor
            .semantic_binding_digest()
            .map_err(|_| ResponsesAttemptBuildError::Binding)?;
        target_identity(
            descriptor.protocol().as_str(),
            descriptor.route().as_str(),
            account,
            descriptor.requested_model().as_str(),
            descriptor
                .model_family()
                .map_or("", plakous_model::ModelFamilyId::as_str),
            descriptor.profile().as_str(),
            semantic_model,
            revisions,
        )
        .map(Self)
    }

    /// Returns the exact target identity.
    #[must_use]
    pub const fn identity(self) -> Digest {
        self.0
    }
}

/// Exact immutable operation authority below the neutral runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesOperationBinding {
    request_authority: Digest,
    execution: Digest,
    request_body: Digest,
    ledger_policy: LedgerPolicy,
    auth_slots: ResponsesAuthSlots,
    replay_safety: ReplaySafety,
}

impl ResponsesOperationBinding {
    /// Returns the admitted request authority identity.
    #[must_use]
    pub const fn request_authority(&self) -> Digest {
        self.request_authority
    }

    /// Returns the exact dialect execution-data identity.
    #[must_use]
    pub const fn execution(&self) -> Digest {
        self.execution
    }

    /// Returns the digest of the exact credential-free request body.
    #[must_use]
    pub const fn request_body(&self) -> Digest {
        self.request_body
    }

    /// Returns the admitted physical-observation policy.
    #[must_use]
    pub const fn ledger_policy(&self) -> LedgerPolicy {
        self.ledger_policy
    }

    /// Returns authorization slots required for the physical generation.
    #[must_use]
    pub const fn auth_slots(&self) -> ResponsesAuthSlots {
        self.auth_slots
    }

    /// Returns what replaying the exact request body may cost.
    #[must_use]
    pub const fn replay_safety(&self) -> ReplaySafety {
        self.replay_safety
    }

    /// The binding of one hosted-retrieval side request carrying `body`, a
    /// body the caller's per-tool allowlist already classified cost-only.
    ///
    /// A side request has no admitted model-request authority or dialect
    /// execution data; both are the fixed side-request identity, so the
    /// binding never matches a model attempt. The body is bound exactly.
    ///
    /// # Errors
    ///
    /// Fails only when a digest cannot be built.
    pub fn retrieval_side_request(
        body: &[u8],
        ledger_policy: LedgerPolicy,
        auth_slots: ResponsesAuthSlots,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        let side_request = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"responses-retrieval-side-request-v1"],
        )
        .map_err(|_| ResponsesAttemptBuildError::Binding)?;
        Ok(Self {
            request_authority: side_request,
            execution: side_request,
            request_body: request_body_digest(body)?,
            ledger_policy,
            auth_slots,
            replay_safety: ReplaySafety::CostOnly,
        })
    }
}

/// Exact logical-attempt identity.
pub type ResponsesAttemptBinding = AttemptBinding<ResponsesOperationBinding, AttemptId>;

/// Exact predicted physical generation supplied to preflight.
pub type ResponsesPhysicalRequestBinding = PhysicalRequestBinding<ResponsesAttemptBinding>;

/// Exact physical request, including the credentialized immutable HTTP value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesPhysicalDispatchBinding {
    physical: ResponsesPhysicalRequestBinding,
    route: Digest,
    credential_authority: ResponsesCredentialAuthority,
    auth_slots: ResponsesAuthSlots,
    request: Digest,
}

impl ResponsesPhysicalDispatchBinding {
    /// Returns the logical-attempt and physical-generation identity.
    #[must_use]
    pub const fn physical(&self) -> &ResponsesPhysicalRequestBinding {
        &self.physical
    }

    /// Returns the complete method/path/header/body request digest.
    #[must_use]
    pub const fn request(&self) -> Digest {
        self.request
    }

    /// Returns the host-derived normalized origin/path/execution identity.
    #[must_use]
    pub const fn route(&self) -> Digest {
        self.route
    }

    /// Returns the exact closed slot-to-generation/account authority supplied
    /// by the owning dialect authority.
    #[must_use]
    pub const fn credential_authority(&self) -> &ResponsesCredentialAuthority {
        &self.credential_authority
    }

    /// Returns the exact authorization slots reserved for this generation.
    #[must_use]
    pub const fn auth_slots(&self) -> ResponsesAuthSlots {
        self.auth_slots
    }
}

/// Immutable credential-free request prepared before the attempt boundary.
///
/// Preparation owns every request-affecting operation: authority validation,
/// replay validation, Responses lowering, exact JSON serialization, body
/// binding, and hosted-effect classification. The value is deliberately
/// linear: consuming it starts one logical attempt, while any physical retry
/// remains inside that admitted family operation and reuses its retained body.
pub struct PreparedResponsesAttempt {
    authority: ResponsesRequestAuthority,
    body: Bytes,
    wire_digest: Digest,
    enforced_output_tokens: Option<NonZeroU32>,
    wire_occurrence_counts: Option<ResponsesWireOccurrenceCounts>,
    operation: ResponsesOperationBinding,
    retry_permitted: bool,
    named_service_tier: bool,
}

impl PreparedResponsesAttempt {
    /// Returns the exact current-operation request authority.
    #[must_use]
    pub const fn authority(&self) -> &ResponsesRequestAuthority {
        &self.authority
    }

    /// Returns a shared handle to the exact serialized request body.
    #[must_use]
    pub fn body(&self) -> Bytes {
        self.body.clone()
    }

    /// Returns the exact credential-free serialized body digest used by model
    /// preparation evidence.
    #[must_use]
    pub const fn wire_digest(&self) -> Digest {
        self.wire_digest
    }

    /// Returns the exact credential-free serialized body size.
    #[must_use]
    pub fn wire_size(&self) -> usize {
        self.body.len()
    }

    /// Returns the output maximum actually present in the exact serialized
    /// body, when the admitted dialect emitted one.
    #[must_use]
    pub const fn enforced_output_tokens(&self) -> Option<NonZeroU32> {
        self.enforced_output_tokens
    }

    /// Returns the checked closed-grammar occurrence vector derived while
    /// inspecting this exact serialized body, when its wire grammar is in the
    /// currently certified family subset.
    #[must_use]
    pub const fn wire_occurrence_counts(&self) -> Option<&ResponsesWireOccurrenceCounts> {
        self.wire_occurrence_counts.as_ref()
    }

    /// Returns every immutable operation fact derived during preparation.
    #[must_use]
    pub const fn operation(&self) -> &ResponsesOperationBinding {
        &self.operation
    }
}

impl fmt::Debug for PreparedResponsesAttempt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedResponsesAttempt")
            .field("authority", &self.authority)
            .field("body_bytes", &self.body.len())
            .field("wire_digest", &self.wire_digest)
            .field("enforced_output_tokens", &self.enforced_output_tokens)
            .field("wire_occurrence_counts", &self.wire_occurrence_counts)
            .field("operation", &self.operation)
            .field("retry_permitted", &self.retry_permitted)
            .field("named_service_tier", &self.named_service_tier)
            .finish()
    }
}

/// Prepares one exact credential-free Responses request before attempt start.
///
/// This is the sole lowering and body-serialization entry point for
/// [`ResponsesAttempt`]. Attempt construction accepts only this sealed value
/// plus cancellation/deadline controls.
///
/// # Errors
///
/// Returns [`ResponsesAttemptBuildError`] when authority, target, replay, auth
/// slots, lowering, serialization, or derived request facts fail closed.
pub fn prepare_responses_attempt(
    authority: ResponsesRequestAuthority,
    request: &ModelRequest,
    replay: Option<ResponsesReplayContext<'_>>,
    data: &ResponsesAttemptDialectData,
) -> Result<PreparedResponsesAttempt, ResponsesAttemptBuildError> {
    prepare_responses_attempt_with(
        authority,
        request,
        replay,
        data,
        lower_responses_request,
        LoweredResponsesRequest::body_bytes,
    )
}

fn prepare_responses_attempt_with<L, S>(
    authority: ResponsesRequestAuthority,
    request: &ModelRequest,
    replay: Option<ResponsesReplayContext<'_>>,
    data: &ResponsesAttemptDialectData,
    mut lower: L,
    mut serialize: S,
) -> Result<PreparedResponsesAttempt, ResponsesAttemptBuildError>
where
    L: for<'a> FnMut(
        &ModelRequest,
        ResponsesRequestConfig<'a>,
    ) -> Result<LoweredResponsesRequest, ResponsesRequestError>,
    S: FnMut(&LoweredResponsesRequest) -> Result<Vec<u8>, ResponsesRequestError>,
{
    if authority.identity().domain() != DigestDomain::ModelBinding
        || data.execution.domain() != DigestDomain::ModelBinding
    {
        return Err(ResponsesAttemptBuildError::Binding);
    }
    ResponsesPrefixBinding::for_request(request, 0, &authority)?;
    if authority_target(&authority)? != data.target {
        return Err(ResponsesAttemptBuildError::Binding);
    }
    let admitted = authority.artifact_binding();
    if !data.replay.matches_target(
        admitted.dialect(),
        admitted.model_family(),
        admitted.model(),
        admitted.account(),
    ) {
        return Err(ResponsesAttemptBuildError::Binding);
    }
    validate_auth_slots(data.ledger_policy, data.auth_slots)?;
    let target = authority.artifact_binding();
    let cache_affinity = authority.cache_affinity();
    let account = target.account();
    let request_config = ResponsesRequestConfig::new(
        target.dialect(),
        target.model_family(),
        target.model(),
        data.request_policy,
        replay,
    )
    .with_cache_affinity(cache_affinity.as_ref())
    .with_account_binding(&account);
    validate_authority_for_config(request, request_config, &authority)
        .map_err(ResponsesRequestError::from)?;
    let lowered = lower(request, request_config)?;
    let lowered = match &data.router_policy {
        Some(policy) => lowered.with_router_policy(policy)?,
        None => lowered,
    };
    let body = Bytes::from(serialize(&lowered)?);
    let inspection = inspect_serialized_body(
        &body,
        data.request_policy
            .requires_closed_wire_occurrence_accounting(),
    )?;
    let wire_digest = prepared_wire_digest(&body)?;
    let request_body = request_body_digest(&body)?;
    let replay_safety = lowered_replay_safety(&lowered)?;
    let operation = ResponsesOperationBinding {
        request_authority: authority.identity(),
        execution: data.execution,
        request_body,
        ledger_policy: data.ledger_policy,
        auth_slots: data.auth_slots,
        replay_safety,
    };
    let retry_permitted = matches!(request.metadata().root(), ModelOperationRoot::Turn(_));
    Ok(PreparedResponsesAttempt {
        authority,
        body,
        wire_digest,
        enforced_output_tokens: inspection.enforced_output_tokens,
        wire_occurrence_counts: inspection.wire_occurrence_counts,
        operation,
        retry_permitted,
        named_service_tier: matches!(
            request.processing_tier(),
            ProcessingTierDisposition::ProviderNamed(_)
        ),
    })
}

/// One item on a logical attempt's live observation channel.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "events are the hot variant; boxing them would allocate per event for a rare retry marker"
)]
pub enum ResponsesObservation {
    /// A typed stream event of the current physical request.
    Event(ResponsesFamilyStreamEvent),
    /// The logical attempt will replay in a new physical request; ordered
    /// after every event of the failed one.
    Retry(ModelRetry),
    /// Content-free progress, including output suppressed by canonical projection.
    Activity(plakous_model::ModelStreamActivity),
}

/// What one physical request's stream had shown before it ended.
#[derive(Clone, Copy, Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts that the replay classifier reads separately"
)]
struct StreamProgress {
    started: bool,
    /// The stream broke and its generation was closed for a replay.
    interrupted: bool,
    delivered: bool,
    /// The stream ended in the provider's own rate-limit or overload refusal,
    /// or a server error before any answer output, and its generation was
    /// closed for a replay.
    refused_in_band: Option<ModelTransportFault>,
    loss: plakous_model::ModelRetryLoss,
    physical_started: Option<Instant>,
    retry_disabled: bool,
    last_semantic_event: Option<Instant>,
    activity: plakous_model::ModelStreamActivity,
    comment_line_open: bool,
    semantic_bound_active: bool,
    last_activity_emission: Option<(Instant, plakous_model::ModelStreamActivity)>,
}

impl StreamProgress {
    fn observe_semantic_event(&mut self, event: &ResponsesFamilyStreamEvent, now: Instant) {
        self.observe_gap(now);
        if matches!(event, ResponsesStreamEventKind::Unknown { .. }) {
            self.activity.keepalive_count = self.activity.keepalive_count.saturating_add(1);
            return;
        }
        if event_starts_visible_output(event) {
            self.activity.output_started = true;
            self.semantic_bound_active = true;
        } else if matches!(event, ResponsesStreamEventKind::OutputItemAdded { .. }) {
            self.semantic_bound_active = false;
        }
        self.last_semantic_event = Some(now);
        self.activity.semantic_gap_ms = 0;
        self.activity.last_semantic_event_elapsed_ms =
            Some(self.physical_started.map_or(0, |started| {
                milliseconds(now.saturating_duration_since(started))
            }));
    }

    fn observe_gap(&mut self, now: Instant) {
        if let Some(last) = self.last_semantic_event {
            self.activity.semantic_gap_ms = milliseconds(now.saturating_duration_since(last));
            if self.semantic_bound_active {
                self.activity.max_semantic_gap_ms = self
                    .activity
                    .max_semantic_gap_ms
                    .max(self.activity.semantic_gap_ms);
            }
        }
    }

    fn observe_comments(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if !self.comment_line_open && *byte == b':' {
                self.activity.keepalive_count = self.activity.keepalive_count.saturating_add(1);
            }
            self.comment_line_open = *byte != b'\n';
        }
    }

    fn activity_to_emit(
        &mut self,
        now: Instant,
        force: bool,
    ) -> Option<plakous_model::ModelStreamActivity> {
        if !force && !self.activity.output_started && self.activity.keepalive_count == 0 {
            return None;
        }
        if !force
            && let Some((last, activity)) = self.last_activity_emission
            && activity.output_started == self.activity.output_started
            && (now.saturating_duration_since(last) < Duration::from_secs(1)
                || activity.keepalive_count == self.activity.keepalive_count)
        {
            return None;
        }
        self.last_activity_emission = Some((now, self.activity));
        Some(self.activity)
    }

    fn semantic_deadline(&self) -> Option<Instant> {
        self.semantic_bound_active
            .then(|| {
                self.last_semantic_event?
                    .checked_add(Duration::from_secs(300))
            })
            .flatten()
    }
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn monotonic_now() -> Instant {
    crate::exchange::time::to_model(crate::exchange::time::FamilyInstant::now())
}

/// One credential-free logical Responses attempt.
pub struct ResponsesAttempt {
    ordinary_round: bool,
    dispatch_fence: Option<plakous_model::ModelDispatchFence>,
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
    pub(super) journal_decoder: Option<Arc<super::model_host::journal::Decoder>>,
    authority: ResponsesRequestAuthority,
    body: Bytes,
    binding: ResponsesAttemptBinding,
    cancellation: CancellationToken,
    deadline: Instant,
    dispatch_timeout: Duration,
    hard_deadline: Option<Instant>,
    observations: Option<mpsc::Sender<ResponsesObservation>>,
    physical: Option<ResponsesPhysicalDispatchBinding>,
    stream: StreamProgress,
    core: FamilyAttemptCore,
    retry_permitted: bool,
    named_service_tier: bool,
}

impl ResponsesAttempt {
    pub(super) const fn with_ordinary_round(mut self, ordinary_round: bool) -> Self {
        self.ordinary_round = ordinary_round;
        self
    }

    pub(super) fn with_dispatch_fence(mut self, context: &plakous_model::ModelCallContext) -> Self {
        self.dispatch_fence = context.dispatch_fence().cloned();
        self
    }

    fn reset_stream(&mut self) {
        let activity = self.stream.activity;
        let last_activity_emission = self.stream.last_activity_emission;
        self.stream = StreamProgress::default();
        self.stream.last_activity_emission = last_activity_emission;
        self.stream.activity.keepalive_count = activity.keepalive_count;
        self.stream.activity.max_semantic_gap_ms = activity.max_semantic_gap_ms;
    }
    /// Starts one logical attempt from immutable request facts plus controls.
    #[must_use]
    pub fn from_prepared(
        prepared: PreparedResponsesAttempt,
        attempt_id: AttemptId,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Self {
        let PreparedResponsesAttempt {
            authority,
            body,
            wire_digest: _,
            enforced_output_tokens: _,
            wire_occurrence_counts: _,
            operation,
            retry_permitted,
            named_service_tier,
        } = prepared;
        let ledger_policy = operation.ledger_policy();
        Self {
            authority,
            ordinary_round: false,
            dispatch_fence: None,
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
            journal_decoder: None,
            body,
            binding: AttemptBinding::new(operation, attempt_id),
            cancellation,
            deadline,
            dispatch_timeout: deadline.saturating_duration_since(monotonic_now()),
            hard_deadline: None,
            observations: None,
            physical: None,
            stream: StreamProgress::default(),
            core: FamilyAttemptCore::new_with_policy(ledger_policy),
            retry_permitted,
            named_service_tier,
        }
    }

    /// Attaches a caller-owned bounded live observation channel.
    ///
    /// Non-terminal events use bounded nonblocking delivery. Saturation or
    /// receiver loss records a gap without delaying or changing the
    /// authoritative terminal result. A retry marker waits for capacity during
    /// the retry delay, so a receiver always learns which events to discard.
    #[must_use]
    pub fn with_observations(mut self, observations: mpsc::Sender<ResponsesObservation>) -> Self {
        self.observations = Some(observations);
        self
    }

    /// Separates each generation's dispatch budget from a caller's hard bound.
    #[must_use]
    pub(in crate::families::responses) fn with_dispatch_deadlines(
        mut self,
        timeout: Duration,
        hard_deadline: Option<Instant>,
    ) -> Self {
        self.dispatch_timeout = timeout;
        self.hard_deadline = hard_deadline;
        self
    }

    /// Returns the exact logical-attempt binding.
    #[must_use]
    pub const fn binding(&self) -> &ResponsesAttemptBinding {
        &self.binding
    }

    /// Returns the exact current-operation request authority.
    #[must_use]
    pub const fn authority(&self) -> &ResponsesRequestAuthority {
        &self.authority
    }

    /// Returns the cooperative logical-operation cancellation token.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Returns this generation's dispatch deadline, never a retry-wait bound.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    fn facts(&self) -> TerminalFacts {
        self.core.terminal_facts()
    }

    fn physical(&self) -> Option<Box<ResponsesPhysicalDispatchBinding>> {
        self.physical.clone().map(Box::new)
    }

    fn cancelled_error(&self) -> ResponsesAttemptError {
        ResponsesAttemptError::Cancelled {
            physical: self.physical(),
            facts: self.facts(),
        }
    }

    fn deadline_error(&self) -> ResponsesAttemptError {
        ResponsesAttemptError::Deadline {
            physical: self.physical(),
            facts: self.facts(),
        }
    }

    fn transport_error(&self, source: HttpFailure) -> ResponsesAttemptError {
        ResponsesAttemptError::Transport {
            physical: self.physical(),
            source,
            facts: self.facts(),
        }
    }

    fn request_binding_error(&self) -> ResponsesAttemptError {
        ResponsesAttemptError::RequestBinding {
            physical: self.physical(),
            facts: self.facts(),
        }
    }
}

impl fmt::Debug for ResponsesAttempt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesAttempt")
            .field("binding", &self.binding)
            .field("body_bytes", &self.body.len())
            .field("cancelled", &self.cancellation.is_cancelled())
            .field("deadline", &"<bounded>")
            .field("replay_safety", &self.binding.operation().replay_safety())
            .field(
                "observations",
                &self.observations.as_ref().map(|_| "<bounded>"),
            )
            .field("physical", &self.physical)
            .finish_non_exhaustive()
    }
}

/// Borrowed, exact preflight inputs for the next physical generation.
pub struct ResponsesPreflightRequest<'a> {
    authority: &'a ResponsesRequestAuthority,
    operation: &'a ResponsesOperationBinding,
    physical: ResponsesPhysicalRequestBinding,
    body: &'a Bytes,
    cancellation: &'a CancellationToken,
    deadline: Instant,
}

impl ResponsesPreflightRequest<'_> {
    /// Returns the exact current request authority.
    #[must_use]
    pub const fn authority(&self) -> &ResponsesRequestAuthority {
        self.authority
    }

    /// Returns the exact operation binding.
    #[must_use]
    pub const fn operation(&self) -> &ResponsesOperationBinding {
        self.operation
    }

    /// Returns the predicted next physical generation.
    #[must_use]
    pub const fn physical(&self) -> &ResponsesPhysicalRequestBinding {
        &self.physical
    }

    /// Returns a shared handle to the exact credential-free JSON body.
    #[must_use]
    pub fn body(&self) -> Bytes {
        self.body.clone()
    }

    /// Borrows the exact credential-free JSON body for inspection.
    #[must_use]
    pub fn body_bytes(&self) -> &[u8] {
        self.body.as_ref()
    }

    /// Returns the cooperative cancellation token.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        self.cancellation
    }

    /// Returns the absolute dispatch deadline: it bounds preflight, retry
    /// waits and each exchange up to its response head, never a streaming body.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }
}

/// Credentialized immutable request returned by dialect preflight.
pub struct ResponsesPreparedPhysicalRequest<G> {
    physical: ResponsesPhysicalRequestBinding,
    request: Request,
    credential_authority: ResponsesCredentialAuthority,
    header_bindings: Vec<ResponsesHeaderBinding>,
    response_head_guard: G,
}

impl<G> ResponsesPreparedPhysicalRequest<G> {
    /// Tags one immutable request with the exact predicted generation.
    #[must_use]
    pub fn new(
        physical: ResponsesPhysicalRequestBinding,
        request: Request,
        credential_authority: ResponsesCredentialAuthority,
        header_bindings: Vec<ResponsesHeaderBinding>,
        response_head_guard: G,
    ) -> Self {
        Self {
            physical,
            request,
            credential_authority,
            header_bindings,
            response_head_guard,
        }
    }
}

impl<G> fmt::Debug for ResponsesPreparedPhysicalRequest<G> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesPreparedPhysicalRequest")
            .field("physical", &self.physical)
            .field("request", &"<credentialized immutable request>")
            .field("credential_authority", &self.credential_authority)
            .field("header_bindings", &self.header_bindings.len())
            .field(
                "response_head_guard",
                &"<opaque lease retained through response head>",
            )
            .finish_non_exhaustive()
    }
}

/// Exact final fence inputs; this function runs synchronously immediately
/// before the one physical exchange.
pub struct ResponsesRevalidationRequest<'a, G> {
    authority: &'a ResponsesRequestAuthority,
    binding: &'a ResponsesPhysicalDispatchBinding,
    request: &'a Request,
    cancellation: &'a CancellationToken,
    deadline: Instant,
    response_head_guard: &'a mut G,
}

impl<G> ResponsesRevalidationRequest<'_, G> {
    /// Returns the exact current request authority.
    #[must_use]
    pub const fn authority(&self) -> &ResponsesRequestAuthority {
        self.authority
    }

    /// Returns the exact physical/request binding.
    #[must_use]
    pub const fn binding(&self) -> &ResponsesPhysicalDispatchBinding {
        self.binding
    }

    /// Returns the immutable credentialized request for dialect validation.
    #[must_use]
    pub const fn request(&self) -> &Request {
        self.request
    }

    /// Returns the cooperative cancellation token.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        self.cancellation
    }

    /// Returns the absolute dispatch deadline: it bounds preflight, retry
    /// waits and each exchange up to its response head, never a streaming body.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Borrows the concrete dialect lease for its one-shot final authorization.
    ///
    /// This request is issued only after all host-side fences and immediately
    /// before the one transport exchange.
    #[must_use]
    pub const fn response_head_guard_mut(&mut self) -> &mut G {
        self.response_head_guard
    }
}

/// Closed reason returned by a dialect-owned preflight/revalidation function.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResponsesDispatchRejection {
    /// Route/model/account/operation authority differed.
    Binding,
    /// Credential acquisition or freshness validation failed.
    Authentication,
    /// Current route/account authority denied dispatch.
    Authorization,
    /// A bounded admission or subscription gate denied dispatch.
    Admission,
    /// The subscription inference class exhausted the conservative
    /// input-liability budget of the current turn scope.
    InferenceInput,
    /// A required authority was temporarily unavailable.
    Unavailable,
    /// Subscription inference class exhausted its content-free reservation counter.
    InferenceClass {
        /// Reservations already charged, including abandoned permits.
        reserved: u32,
        /// Immutable inference-class allowance.
        allowance: u32,
    },
}

/// Future returned by one narrow asynchronous preflight function.
pub type ResponsesPreflightFuture<'a, G> = Pin<
    Box<
        dyn Future<Output = Result<ResponsesPreparedPhysicalRequest<G>, ResponsesDispatchRejection>>
            + Send
            + 'a,
    >,
>;

/// Closed async preflight function shape; no dialect trait or callback object.
pub type ResponsesPreflightFn<D, G> =
    for<'a> fn(&'a D, ResponsesPreflightRequest<'a>) -> ResponsesPreflightFuture<'a, G>;

/// Closed synchronous final revalidation function shape.
pub type ResponsesRevalidateFn<D, G> = for<'a> fn(
    &'a D,
    ResponsesRevalidationRequest<'a, G>,
) -> Result<(), ResponsesDispatchRejection>;

/// Trusted typed dialect adapter for the two authorization boundaries.
///
/// The semantic revisions, rather than unstable function addresses, are bound
/// into every operation identity. A dialect adapter is trusted to increment
/// the applicable revision whenever either function's dispatch-affecting
/// semantics change. The service never accepts an unbound replacement hook.
pub struct ResponsesAuthorizationAdapter<D, G> {
    preflight_revision: u32,
    final_authorization_revision: u32,
    preflight: ResponsesPreflightFn<D, G>,
    revalidate: ResponsesRevalidateFn<D, G>,
    credential_rejected: Option<ResponsesCredentialRejectedFn<D>>,
    transport_failed: Option<fn(&mut G, HttpFailure)>,
}

/// Closed async hook run once after an HTTP 401 head, before the single
/// refresh-and-retry re-dispatch. It must force a credential refresh; the
/// next preflight then acquires the renewed grant. Not part of the host
/// behavior identity: it changes no wire byte of any dispatch.
pub type ResponsesCredentialRejectedFn<D> = for<'a> fn(
    &'a D,
) -> Pin<
    Box<dyn Future<Output = Result<(), ResponsesDispatchRejection>> + Send + 'a>,
>;

impl<D, G> ResponsesAuthorizationAdapter<D, G> {
    /// Binds exact semantic revisions to one typed function pair.
    ///
    /// # Errors
    ///
    /// Rejects zero, which is reserved for an unversioned/untrusted adapter.
    pub const fn new(
        preflight_revision: u32,
        final_authorization_revision: u32,
        preflight: ResponsesPreflightFn<D, G>,
        revalidate: ResponsesRevalidateFn<D, G>,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        if preflight_revision == 0 || final_authorization_revision == 0 {
            return Err(ResponsesAttemptBuildError::DialectIdentity);
        }
        Ok(Self {
            preflight_revision,
            final_authorization_revision,
            preflight,
            revalidate,
            credential_rejected: None,
            transport_failed: None,
        })
    }

    /// Settles the retained dispatch guard using trusted transport evidence.
    #[must_use]
    pub const fn with_transport_failed(mut self, settle: fn(&mut G, HttpFailure)) -> Self {
        self.transport_failed = Some(settle);
        self
    }

    /// Installs the credential-rejection hook that enables one
    /// refresh-and-retry after an HTTP 401 head (see
    /// [`ResponsesAttemptService::execute`]).
    #[must_use]
    pub const fn with_credential_rejected(
        mut self,
        credential_rejected: ResponsesCredentialRejectedFn<D>,
    ) -> Self {
        self.credential_rejected = Some(credential_rejected);
        self
    }

    /// Returns the semantic revision of credential/route preflight.
    #[must_use]
    pub const fn preflight_revision(&self) -> u32 {
        self.preflight_revision
    }

    /// Returns the semantic revision of final dispatch authorization.
    #[must_use]
    pub const fn final_authorization_revision(&self) -> u32 {
        self.final_authorization_revision
    }
}

impl<D, G> Clone for ResponsesAuthorizationAdapter<D, G> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D, G> Copy for ResponsesAuthorizationAdapter<D, G> {}

impl<D, G> fmt::Debug for ResponsesAuthorizationAdapter<D, G> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesAuthorizationAdapter")
            .field("preflight_revision", &self.preflight_revision)
            .field(
                "final_authorization_revision",
                &self.final_authorization_revision,
            )
            .finish_non_exhaustive()
    }
}

/// Immutable execution data shared by one admitted dialect service.
#[derive(Clone, Debug)]
pub struct ResponsesAttemptDialectData {
    target: ResponsesAttemptTarget,
    execution: Digest,
    host_behavior: Digest,
    ledger_policy: LedgerPolicy,
    auth_slots: ResponsesAuthSlots,
    request_policy: ResponsesRequestPolicy,
    stream: ResponsesStreamDialectData,
    stream_limits: ResponsesStreamLimits,
    replay: ResponsesReplayProjection,
    storage: ResponsesStorageMode,
    provider_error_policy: ResponsesProviderErrorPolicy,
    error_limits: ResponsesResponseLimits,
    provider_request_id_header: Option<HeaderName>,
    allow_missing_sse_content_type: bool,
    router_policy: Option<ResponsesRouterPolicy>,
    wrapped_overload: bool,
}

impl ResponsesAttemptDialectData {
    /// Builds one exact, provider-name-free execution table.
    ///
    /// # Errors
    ///
    /// This host admits requests whose provider authority is complete at the
    /// final revalidation fence immediately before transport.
    pub fn new<D, G>(
        dialect_revision: u32,
        target: ResponsesAttemptTarget,
        client: &Client,
        authorization: &ResponsesAuthorizationAdapter<D, G>,
        ledger_policy: LedgerPolicy,
        auth_slots: ResponsesAuthSlots,
        request_policy: ResponsesRequestPolicy,
        stream: ResponsesStreamDialectData,
        stream_limits: ResponsesStreamLimits,
        replay: ResponsesReplayProjection,
        storage: ResponsesStorageMode,
        provider_error_policy: ResponsesProviderErrorPolicy,
        error_limits: ResponsesResponseLimits,
        provider_request_id_header: Option<HeaderName>,
        allow_missing_sse_content_type: bool,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        if dialect_revision == 0 {
            return Err(ResponsesAttemptBuildError::DialectIdentity);
        }
        if !request_and_terminal_storage_agree(request_policy.storage(), storage) {
            return Err(ResponsesAttemptBuildError::DialectIdentity);
        }
        validate_auth_slots(ledger_policy, auth_slots)?;
        let host_behavior = host_behavior_identity(client, authorization)?;
        let execution = dialect_execution_identity(
            dialect_revision,
            target,
            host_behavior,
            ledger_policy,
            auth_slots,
            request_policy,
            &stream,
            stream_limits,
            &replay,
            storage,
            provider_error_policy,
            error_limits,
            provider_request_id_header.as_ref(),
            allow_missing_sse_content_type,
        )?;
        Ok(Self {
            target,
            execution,
            host_behavior,
            ledger_policy,
            auth_slots,
            request_policy,
            stream,
            stream_limits,
            replay,
            storage,
            provider_error_policy,
            error_limits,
            provider_request_id_header,
            allow_missing_sse_content_type,
            router_policy: None,
            wrapped_overload: false,
        })
    }

    /// Classifies the route's proven HTTP 401 that wraps an upstream HTTP 503
    /// overload as [`ResponsesHttpStatusClass::WrappedOverload`]: its parsed
    /// error has type `authentication_error` and a message that starts with
    /// `authentication failed (status=503)` and names
    /// `Too many concurrent requests`. Every other 401 stays a credential
    /// rejection. Like the credential-rejection hook it changes no wire byte
    /// of any dispatch, so it is not part of the execution identity.
    #[must_use]
    pub const fn with_wrapped_overload(mut self) -> Self {
        self.wrapped_overload = true;
        self
    }

    /// Attaches one strict route-evidenced router request extension.
    ///
    /// # Errors
    ///
    /// Rejects an invalid router execution identity or digest construction.
    pub fn with_router_policy(
        mut self,
        policy: ResponsesRouterPolicy,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        let router = policy
            .execution_identity()
            .map_err(|_| ResponsesAttemptBuildError::DialectIdentity)?;
        self.execution = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"responses-dialect-router-extension-v1",
                self.execution.identity_bytes().as_slice(),
                router.identity_bytes().as_slice(),
            ],
        )
        .map_err(|_| ResponsesAttemptBuildError::DialectIdentity)?;
        self.router_policy = Some(policy);
        Ok(self)
    }

    /// Returns the exact identity callers bind into [`ResponsesAttempt`].
    #[must_use]
    pub const fn execution(&self) -> Digest {
        self.execution
    }

    /// Returns the required physical-observation policy.
    #[must_use]
    pub const fn ledger_policy(&self) -> LedgerPolicy {
        self.ledger_policy
    }

    /// Returns authorization slots required for each physical generation.
    #[must_use]
    pub const fn auth_slots(&self) -> ResponsesAuthSlots {
        self.auth_slots
    }
}

const fn request_and_terminal_storage_agree(
    request: ResponsesStoragePolicy,
    terminal: ResponsesStorageMode,
) -> bool {
    matches!(
        (request, terminal),
        (
            ResponsesStoragePolicy::Stateless,
            ResponsesStorageMode::Stateless
        ) | (
            ResponsesStoragePolicy::ProviderStored,
            ResponsesStorageMode::ProviderStored
        )
    )
}

/// One concrete single-exchange Responses attempt service.
pub struct ResponsesAttemptService<D, G> {
    client: Client,
    dialect: Arc<D>,
    data: ResponsesAttemptDialectData,
    authorization: ResponsesAuthorizationAdapter<D, G>,
}

impl<D, G> ResponsesAttemptService<D, G>
where
    D: Send + Sync + 'static,
    G: Send + 'static,
{
    /// Binds a strict provider-blind HTTP client and closed dialect functions.
    ///
    /// `G` is a subscription/unmetered request lease retained through response
    /// head. It carries no external billing or dispatch authority.
    ///
    /// # Errors
    ///
    /// Rejects a client or authorization adapter whose exact bound behavior
    /// differs from the admitted dialect data.
    pub fn new(
        client: Client,
        dialect: Arc<D>,
        data: ResponsesAttemptDialectData,
        authorization: ResponsesAuthorizationAdapter<D, G>,
    ) -> Result<Self, ResponsesAttemptBuildError> {
        if host_behavior_identity(&client, &authorization)? != data.host_behavior {
            return Err(ResponsesAttemptBuildError::DialectIdentity);
        }
        Ok(Self {
            client,
            dialect,
            data,
            authorization,
        })
    }

    /// Admits and runs one bound logical operation.
    ///
    /// Service admission is sealed before the inner future is dropped, even on
    /// cancellation or panic. The host performs no redirect, route fallback,
    /// or credential fallback. When the attempt permits retry (an ordinary
    /// turn), the same logical attempt is re-sent under
    /// [`crate::exchange::attempt::RetryPolicy::TURN`]: after a refusal or an unsent request, after a
    /// failure past send or a stream cut, including a begun local tool call, when the
    /// request is cost-only, and after one HTTP 401 head through the
    /// credential-rejection hook, which forces one refresh. Every re-send
    /// shares the policy's physical budget; a hosted effect or a second 401
    /// ends the attempt as-is. Session workflows retry only exact transport
    /// evidence that the request was not fully sent, never an HTTP response.
    pub fn execute(&self, attempt: ResponsesAttempt) -> ResponsesAttemptFuture {
        if attempt.binding.operation().execution() != self.data.execution
            || attempt.binding.operation().ledger_policy() != self.data.ledger_policy
            || attempt.binding.operation().auth_slots() != self.data.auth_slots
        {
            attempt.core.mark_failed();
            let facts = attempt.facts();
            let physical = attempt.physical();
            return Box::pin(
                async move { Err(ResponsesAttemptError::Binding { physical, facts }) },
            );
        }
        if let Err(source) = admit_attempt(&attempt) {
            attempt.core.mark_failed();
            let facts = attempt.facts();
            let physical = attempt.physical();
            return Box::pin(async move {
                Err(ResponsesAttemptError::Observation {
                    physical,
                    source,
                    facts,
                })
            });
        }
        let admission =
            LifecycleLedgerAdmission::new(attempt.core.lifecycle(), attempt.core.observations());
        let host = FamilyExchange {
            timeout: attempt.dispatch_timeout,
            hard_deadline: attempt.hard_deadline.map(crate::exchange::time::from_model),
            turn_rooted: attempt.retry_permitted,
            redispatch_available: true,
            retry_delivery: RetryDelivery::DuringDelay,
        };
        let cancellation = attempt.cancellation.clone();
        let mut hooks = ResponsesExchange {
            client: self.client.clone(),
            dialect: Arc::clone(&self.dialect),
            data: self.data.clone(),
            authorization: self.authorization,
            attempt,
        };
        Box::pin(AdmissionFirstFuture::new(
            async move { host.run(&mut hooks, &cancellation).await },
            Some(admission),
        ))
    }
}

impl<D, G> fmt::Debug for ResponsesAttemptService<D, G> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesAttemptService")
            .field("client", &self.client)
            .field("dialect", &"<closed dialect data>")
            .field("data", &self.data)
            .field("authorization", &self.authorization)
            .finish()
    }
}

/// Owned service future for one admitted logical operation.
pub type ResponsesAttemptFuture =
    Pin<Box<dyn Future<Output = Result<ResponsesAttemptResponse, ResponsesAttemptError>> + Send>>;

/// Closed typed terminal returned by one successfully decoded Responses stream.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum ResponsesAttemptTerminal {
    /// Successful completed aggregate.
    Completed(ResponsesTerminalProjection),
    /// Explicit incomplete/truncated aggregate.
    Incomplete(ResponsesTerminalProjection),
    /// Explicit failed aggregate.
    Failed(ResponsesTerminalProjection),
    /// Terminal in-stream provider error without a response aggregate.
    ProviderError(ResponsesProviderError),
}

impl ResponsesAttemptTerminal {
    /// Reports whether the provider operation completed successfully.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        matches!(self, Self::Completed(_))
    }
}

/// One exact authoritative terminal plus observation-delivery facts.
#[derive(Debug, PartialEq)]
pub struct ResponsesAttemptResponse {
    binding: ResponsesAttemptBinding,
    physical: ResponsesPhysicalDispatchBinding,
    terminal: ResponsesAttemptTerminal,
    facts: TerminalFacts,
    observations_delivered: usize,
    observations_dropped: usize,
}

impl ResponsesAttemptResponse {
    /// Returns the exact logical-attempt binding.
    #[must_use]
    pub const fn binding(&self) -> &ResponsesAttemptBinding {
        &self.binding
    }

    /// Returns the exact host-verified physical dispatch binding.
    #[must_use]
    pub const fn physical(&self) -> &ResponsesPhysicalDispatchBinding {
        &self.physical
    }

    /// Returns the number of non-terminal events accepted by the live channel.
    ///
    /// This count is observational only; saturation and receiver loss do not
    /// alter the terminal classification.
    #[must_use]
    pub const fn observations_delivered(&self) -> usize {
        self.observations_delivered
    }

    /// Returns non-terminal observations dropped by a full or closed channel.
    #[must_use]
    pub const fn observations_dropped(&self) -> usize {
        self.observations_dropped
    }

    /// Returns the one typed terminal classification.
    #[must_use]
    pub const fn terminal(&self) -> &ResponsesAttemptTerminal {
        &self.terminal
    }

    /// Returns conservative physical-attempt facts.
    #[must_use]
    pub const fn facts(&self) -> TerminalFacts {
        self.facts
    }

    /// Consumes the response without cloning native aggregate material.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        ResponsesAttemptBinding,
        ResponsesPhysicalDispatchBinding,
        ResponsesAttemptTerminal,
        TerminalFacts,
        usize,
        usize,
    ) {
        (
            self.binding,
            self.physical,
            self.terminal,
            self.facts,
            self.observations_delivered,
            self.observations_dropped,
        )
    }
}

#[cfg(test)]
mod tests;
