//! Single-admission, single-terminal attempt host for protocol families.
mod binding;
mod core;
mod facts;
mod retry;
mod summary;
mod terminal;
pub use summary::{AttemptPhase, AttemptRetryDecline, AttemptSummary};

pub use binding::{AttemptBinding, PhysicalRequestBinding};
pub use core::{FamilyAttemptCore, FamilyCoreError, ObservationSnapshot};
pub use facts::{PhysicalRequestOutcome, ProviderAcceptance};
pub use retry::{
    FailurePoint, Jitter, LongStreamReplayBudget, ReplaySafety, RetryPolicy, RetryWait,
    UnreachableRideOut, body_reports_usage_limit, retry_after_seconds, terminal_usage_error,
    value_reports_usage_limit,
};
#[cfg(any(feature = "chat-completions", feature = "messages"))]
pub(crate) use retry::{value_reports_overload, value_reports_server_error};
pub use terminal::{ExchangeBreak, FailureRisk, ProviderRefusal, RetryClass, TerminalFacts};

use std::fmt;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use futures_channel::mpsc;
use futures_util::SinkExt;
use plakous_model::{
    AttemptId, BlockStart, CancellationToken, ContentBlock, Digest, ModelCallContext, ModelEvent,
    ModelHttpStatus, ModelProviderCode, ModelProviderRequestId, ModelResponse, ModelRetryDelay,
    ToolExecutionOwner,
};
use tower_service::Service;

use super::FamilyWire;
use std::marker::PhantomData;

/// Exact immutable authority for one credential-free family operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyOperationBinding {
    target: Digest,
    plan: Digest,
    operation: Digest,
    replay_safety: ReplaySafety,
}

impl FamilyOperationBinding {
    /// Creates a binding from an exact target, validated plan, and lowered operation.
    #[must_use]
    pub const fn new(
        target: Digest,
        plan: Digest,
        operation: Digest,
        replay_safety: ReplaySafety,
    ) -> Self {
        Self {
            target,
            plan,
            operation,
            replay_safety,
        }
    }

    /// Returns the route/account/model/dialect target identity.
    #[must_use]
    pub const fn target(&self) -> Digest {
        self.target
    }
    /// Returns the validated canonical plan identity.
    #[must_use]
    pub const fn plan(&self) -> Digest {
        self.plan
    }
    /// Returns the exact credential-free operation identity.
    #[must_use]
    pub const fn operation(&self) -> Digest {
        self.operation
    }
    /// Returns what replaying the exact request body can cost.
    #[must_use]
    pub const fn replay_safety(&self) -> ReplaySafety {
        self.replay_safety
    }
}

/// Exact logical family-attempt identity.
pub type FamilyAttemptBinding = AttemptBinding<FamilyOperationBinding, AttemptId>;
/// Exact active physical-request identity.
pub type FamilyPhysicalRequestBinding = PhysicalRequestBinding<FamilyAttemptBinding>;
/// Bounded receiver for normalized observations.
pub type FamilyAttemptEventReceiver<W> =
    mpsc::Receiver<Result<ModelEvent, FamilyAttemptProtocolError<W>>>;

/// Redaction-safe family/protocol failure supplied by a dialect hook.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyAttemptProtocolError<W: FamilyWire> {
    wire: PhantomData<W>,
    terminal_facts: Option<Box<TerminalFacts>>,
    message: String,
    diagnostic: Option<Box<FamilyErrorDiagnostic>>,
    http_status: Option<ModelHttpStatus>,
    retry_after: Option<ModelRetryDelay>,
    refusal: Option<ProviderRefusal>,
    context_overflow: bool,
    usage_limit: bool,
    compatibility_drift: bool,
    exchange_break: ExchangeBreak,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct FamilyErrorDiagnostic {
    detail: Option<plakous_model::SafeDiagnostic>,
    provider_code: Option<ModelProviderCode>,
    provider_request_id: Option<ModelProviderRequestId>,
}

impl<W: FamilyWire> FamilyAttemptProtocolError<W> {
    pub(super) fn with_terminal_facts(mut self, facts: TerminalFacts) -> Self {
        self.terminal_facts = Some(Box::new(facts));
        self
    }
    /// Conservative facts when this failure closed an admitted operation.
    #[must_use]
    pub fn terminal_facts(&self) -> Option<TerminalFacts> {
        self.terminal_facts.as_deref().copied()
    }
    /// Conservative acceptance when this failure closed an admitted operation.
    #[must_use]
    pub fn provider_acceptance(&self) -> Option<ProviderAcceptance> {
        self.terminal_facts()
            .map(TerminalFacts::provider_acceptance)
    }
    /// Attaches the redacted physical transport tuple without changing human text.
    #[must_use]
    pub fn with_detail(mut self, detail: impl AsRef<str>) -> Self {
        self.diagnostic.get_or_insert_default().detail =
            Some(plakous_model::SafeDiagnostic::new(detail));
        self
    }

    /// Returns the optional redacted physical transport tuple.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.diagnostic
            .as_ref()?
            .detail
            .as_ref()
            .map(plakous_model::SafeDiagnostic::as_str)
    }

    /// Creates a bounded, redaction-safe failure.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            wire: PhantomData,
            terminal_facts: None,
            message: message.into(),
            diagnostic: None,
            http_status: None,
            retry_after: None,
            refusal: None,
            context_overflow: false,
            usage_limit: false,
            compatibility_drift: false,
            exchange_break: ExchangeBreak::Protocol,
        }
    }
    /// Attaches a validated provider HTTP status.
    #[must_use]
    pub const fn with_http_status(mut self, status: ModelHttpStatus) -> Self {
        self.http_status = Some(status);
        self
    }
    /// Attaches a validated provider error code or type.
    #[must_use]
    pub fn with_provider_code(mut self, code: ModelProviderCode) -> Self {
        self.diagnostic.get_or_insert_default().provider_code = Some(code);
        self
    }
    /// Returns the validated provider error code or type, when available.
    #[must_use]
    pub fn provider_code(&self) -> Option<&ModelProviderCode> {
        self.diagnostic.as_ref()?.provider_code.as_ref()
    }

    /// Attaches a validated request id for correlation without adding it to the message.
    #[must_use]
    pub fn with_provider_request_id(mut self, request_id: ModelProviderRequestId) -> Self {
        self.diagnostic.get_or_insert_default().provider_request_id = Some(request_id);
        self
    }

    /// Returns a validated request id for this failure, when available.
    #[must_use]
    pub fn provider_request_id(&self) -> Option<&ModelProviderRequestId> {
        self.diagnostic.as_ref()?.provider_request_id.as_ref()
    }
    /// Attaches bounded provider retry-delay advice.
    #[must_use]
    pub const fn with_retry_after(mut self, retry_after: ModelRetryDelay) -> Self {
        self.retry_after = Some(retry_after);
        self
    }
    /// Returns the redaction-safe diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
    /// Returns the typed HTTP status, when the failure came from a response.
    #[must_use]
    pub const fn http_status(&self) -> Option<ModelHttpStatus> {
        self.http_status
    }
    /// Names this failure as a refusal the provider itself identified.
    ///
    /// A dialect attaches this only when the provider said exactly why it
    /// refused. It does not by itself say the outcome is definite: the caller
    /// still weighs what the exchange produced.
    #[must_use]
    pub const fn with_refusal(mut self, refusal: ProviderRefusal) -> Self {
        self.refusal = Some(refusal);
        self
    }

    /// Marks exhausted quota, billing, or entitlement: from the error body,
    /// or from a dialect that read the provider's attestation elsewhere. The
    /// marked error is permanent and its retry refusal is cleared.
    #[must_use]
    pub const fn with_usage_limit(mut self) -> Self {
        self.usage_limit = true;
        self.refusal = None;
        self
    }

    /// Whether the provider reported exhausted quota or entitlement.
    #[must_use]
    pub const fn usage_limit(&self) -> bool {
        self.usage_limit
    }

    /// Marks a dialect-proven refusal of its compiled adapter contract.
    #[must_use]
    pub const fn with_compatibility_drift(mut self) -> Self {
        self.compatibility_drift = true;
        self.refusal = None;
        self
    }

    /// Whether the dialect proved a compiled-contract rejection.
    #[must_use]
    pub const fn compatibility_drift(&self) -> bool {
        self.compatibility_drift
    }

    /// Marks a rejection the provider gave because the request's input
    /// exceeded the model's context window. It is not a refusal to retry: the
    /// same request would be rejected again.
    #[must_use]
    pub const fn with_context_overflow(mut self) -> Self {
        self.context_overflow = true;
        self
    }

    /// Returns whether the provider rejected the input as over its window.
    #[must_use]
    pub const fn context_overflow(&self) -> bool {
        self.context_overflow
    }

    /// Names how the exchange broke; the kernel owning the exchange sets it.
    #[must_use]
    pub const fn with_exchange_break(mut self, exchange_break: ExchangeBreak) -> Self {
        self.exchange_break = exchange_break;
        self
    }

    /// Returns how the exchange broke, when no refusal was named.
    #[must_use]
    pub const fn exchange_break(&self) -> ExchangeBreak {
        self.exchange_break
    }

    /// Returns the provider's own name for this refusal, when it gave one.
    #[must_use]
    pub const fn refusal(&self) -> Option<ProviderRefusal> {
        self.refusal
    }

    /// Returns bounded provider retry-delay advice, when present.
    #[must_use]
    pub const fn retry_after(&self) -> Option<ModelRetryDelay> {
        self.retry_after
    }
}

impl<W: FamilyWire> fmt::Display for FamilyAttemptProtocolError<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl<W: FamilyWire> std::error::Error for FamilyAttemptProtocolError<W> {}

/// Provider-neutral attempt failure with conservative terminal facts.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FamilyAttemptError<W: FamilyWire> {
    /// Cooperative cancellation was acknowledged.
    Cancelled {
        /// Facts are present only after private service admission.
        facts: Option<TerminalFacts>,
    },
    /// Observation delivery failed or its one-terminal fence was violated.
    Delivery {
        /// Conservative facts at delivery failure.
        facts: TerminalFacts,
    },
    /// A dialect/transport/protocol hook returned a typed safe failure.
    Protocol {
        /// Redaction-safe dialect/transport failure.
        source: FamilyAttemptProtocolError<W>,
        /// Conservative facts at protocol failure.
        facts: TerminalFacts,
    },
    /// Admission, physical-generation, or terminal observation ordering failed.
    Observation {
        /// Shared lifecycle/observation failure.
        source: FamilyCoreError,
        /// Conservative facts at observation failure.
        facts: TerminalFacts,
    },
    /// A service returned authority for another logical operation.
    Binding {
        /// Conservative facts at binding rejection.
        facts: TerminalFacts,
    },
    /// A service violated admission or one-terminal result rules.
    ServiceContract {
        /// Conservative facts at service-contract failure.
        facts: TerminalFacts,
    },
    /// Readiness failed before private admission.
    Unavailable,
}

impl<W: FamilyWire> FamilyAttemptError<W> {
    /// Creates a fact-bearing protocol failure.
    #[must_use]
    pub fn protocol(source: FamilyAttemptProtocolError<W>, facts: TerminalFacts) -> Self {
        Self::Protocol {
            source: source.with_terminal_facts(facts),
            facts,
        }
    }

    /// Returns facts when private admission occurred.
    #[must_use]
    pub const fn facts(&self) -> Option<TerminalFacts> {
        match self {
            Self::Cancelled { facts } => *facts,
            Self::Delivery { facts }
            | Self::Protocol { facts, .. }
            | Self::Observation { facts, .. }
            | Self::Binding { facts }
            | Self::ServiceContract { facts } => Some(*facts),
            Self::Unavailable => None,
        }
    }

    /// Returns the conservative provider-acceptance fact, when admission
    /// reached a fact-bearing terminal path.
    #[must_use]
    pub const fn provider_acceptance(&self) -> Option<ProviderAcceptance> {
        match self.facts() {
            Some(facts) => Some(facts.provider_acceptance()),
            None => None,
        }
    }

    /// Returns typed provider HTTP status from a protocol failure.
    #[must_use]
    pub const fn http_status(&self) -> Option<ModelHttpStatus> {
        match self {
            Self::Protocol { source, .. } => source.http_status(),
            _ => None,
        }
    }

    /// Returns bounded provider retry-delay advice from a protocol failure.
    #[must_use]
    pub const fn retry_after(&self) -> Option<ModelRetryDelay> {
        match self {
            Self::Protocol { source, .. } => source.retry_after(),
            _ => None,
        }
    }

    /// Returns the provider's own name for this refusal, when it gave one.
    #[must_use]
    pub const fn provider_refusal(&self) -> Option<ProviderRefusal> {
        match self {
            Self::Protocol { source, .. } => source.refusal(),
            _ => None,
        }
    }

    /// Whether a hook reported exhausted quota or entitlement.
    #[must_use]
    pub const fn usage_limit(&self) -> bool {
        match self {
            Self::Protocol { source, .. } => source.usage_limit(),
            _ => false,
        }
    }

    /// Whether a dialect proved that its compiled adapter contract was refused.
    #[must_use]
    pub const fn compatibility_drift(&self) -> bool {
        match self {
            Self::Protocol { source, .. } => source.compatibility_drift(),
            _ => false,
        }
    }

    /// Returns whether the provider rejected the input as over its window.
    #[must_use]
    pub const fn context_overflow(&self) -> bool {
        match self {
            Self::Protocol { source, .. } => source.context_overflow(),
            _ => false,
        }
    }

    /// Returns how the exchange broke. Only a hook failure can be a
    /// transport break; every other variant is a local protocol failure.
    #[must_use]
    pub const fn exchange_break(&self) -> ExchangeBreak {
        match self {
            Self::Protocol { source, .. } => source.exchange_break(),
            _ => ExchangeBreak::Protocol,
        }
    }
}

impl<W: FamilyWire> fmt::Display for FamilyAttemptError<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { .. } => write!(formatter, "{} attempt cancelled", W::NAME),
            Self::Delivery { .. } => write!(formatter, "{} observation delivery failed", W::NAME),
            Self::Protocol { source, .. } => fmt::Display::fmt(source, formatter),
            Self::Observation { source, .. } => fmt::Display::fmt(source, formatter),
            Self::Binding { .. } => write!(formatter, "{} response binding mismatch", W::NAME),
            Self::ServiceContract { .. } => {
                write!(formatter, "{} service contract violation", W::NAME)
            }
            Self::Unavailable => write!(formatter, "{} service unavailable", W::NAME),
        }
    }
}

impl<W: FamilyWire> std::error::Error for FamilyAttemptError<W> {}

/// Cloneable cancellation-aware bounded observation sink.
#[derive(Clone)]
pub struct FamilyAttemptEventSink<W: FamilyWire> {
    sender: mpsc::Sender<Result<ModelEvent, FamilyAttemptProtocolError<W>>>,
    cancellation: CancellationToken,
    terminal: Arc<AtomicBool>,
    core: FamilyAttemptCore,
}

impl<W: FamilyWire> FamilyAttemptEventSink<W> {
    /// Emits one non-terminal observation under bounded backpressure.
    pub async fn send(&mut self, event: ModelEvent) -> Result<(), FamilyAttemptError<W>> {
        if self.cancellation.is_cancelled() {
            return Err(self.cancelled());
        }
        if matches!(event, ModelEvent::ResponseCompleted(_)) {
            return Err(self.contract());
        }
        let visible = event_has_visible_output(&event);
        let hosted = event_has_hosted_effect(&event);
        if hosted && !W::HOSTED_EFFECTS {
            return Err(self.contract());
        }
        self.core
            .observe_received_event(hosted)
            .map_err(|source| self.observation(source))?;
        self.send_item(Ok(event), false).await?;
        self.core.observe_after_emit(visible);
        Ok(())
    }

    /// Emits a typed retry notice without observing it as provider output:
    /// the attempt facts are unchanged.
    pub async fn send_retry(
        &mut self,
        retry: plakous_model::ModelRetry,
    ) -> Result<(), FamilyAttemptError<W>> {
        self.send_item(Ok(ModelEvent::Retry(retry)), false).await
    }

    /// Emits one terminal protocol error and closes the channel.
    pub async fn send_error(
        &mut self,
        error: FamilyAttemptProtocolError<W>,
    ) -> Result<(), FamilyAttemptError<W>> {
        self.send_item(Err(error), true).await
    }

    async fn send_item(
        &mut self,
        item: Result<ModelEvent, FamilyAttemptProtocolError<W>>,
        terminal: bool,
    ) -> Result<(), FamilyAttemptError<W>> {
        if self.cancellation.is_cancelled() {
            return Err(self.cancelled());
        }
        if terminal {
            if self
                .terminal
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(FamilyAttemptError::<W>::Delivery {
                    facts: self.core.terminal_facts(),
                });
            }
        } else if self.terminal.load(Ordering::Acquire) {
            return Err(FamilyAttemptError::<W>::Delivery {
                facts: self.core.terminal_facts(),
            });
        }
        let result = tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(self.cancelled()),
            sent = self.sender.send(item) => sent.map_err(|_| FamilyAttemptError::Delivery {
                facts: self.core.terminal_facts(),
            }),
        };
        if terminal {
            self.sender.close_channel();
        }
        result
    }

    fn contract(&self) -> FamilyAttemptError<W> {
        FamilyAttemptError::ServiceContract {
            facts: self.core.terminal_facts(),
        }
    }
    fn cancelled(&self) -> FamilyAttemptError<W> {
        FamilyAttemptError::<W>::Cancelled {
            facts: self
                .core
                .is_service_admitted()
                .then(|| self.core.terminal_facts()),
        }
    }
    fn observation(&self, source: FamilyCoreError) -> FamilyAttemptError<W> {
        FamilyAttemptError::<W>::Observation {
            source,
            facts: self.core.terminal_facts(),
        }
    }
}

impl<W: FamilyWire> fmt::Debug for FamilyAttemptEventSink<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FamilyAttemptEventSink<W>")
            .field("cancelled", &self.cancellation.is_cancelled())
            .field("terminal", &self.terminal.load(Ordering::Acquire))
            .field("facts", &self.core.terminal_facts())
            .finish_non_exhaustive()
    }
}

/// One owned credential-free family logical operation.
pub struct FamilyAttempt<W: FamilyWire> {
    binding: FamilyAttemptBinding,
    context: ModelCallContext,
    events: FamilyAttemptEventSink<W>,
    core: FamilyAttemptCore,
}

impl<W: FamilyWire> FamilyAttempt<W> {
    /// Creates an attempt and its bounded observation receiver.
    #[must_use]
    pub fn with_event_channel(
        operation: FamilyOperationBinding,
        context: ModelCallContext,
        capacity: NonZeroUsize,
    ) -> (Self, FamilyAttemptEventReceiver<W>) {
        let core = FamilyAttemptCore::default();
        let (sender, receiver) = mpsc::channel(capacity.get());
        let events = FamilyAttemptEventSink {
            sender,
            cancellation: context.cancellation().clone(),
            terminal: Arc::new(AtomicBool::new(false)),
            core: core.clone(),
        };
        let binding = AttemptBinding::new(operation, context.attempt_id());
        (
            Self {
                binding,
                context,
                events,
                core,
            },
            receiver,
        )
    }

    /// Returns exact target, plan, operation and attempt authority.
    #[must_use]
    pub const fn binding(&self) -> &FamilyAttemptBinding {
        &self.binding
    }
    /// Returns cancellation/deadline/attempt context.
    #[must_use]
    pub const fn context(&self) -> &ModelCallContext {
        &self.context
    }
    /// Returns mutable bounded observation delivery.
    #[must_use]
    pub const fn events_mut(&mut self) -> &mut FamilyAttemptEventSink<W> {
        &mut self.events
    }
    /// Publishes the checked terminal for this exact attempt at most once.
    pub async fn publish_terminal(
        &mut self,
        sealed: &FamilyAttemptResponse<W>,
    ) -> Result<(), FamilyAttemptError<W>> {
        if sealed.binding != self.binding || sealed.facts != self.terminal_facts() {
            return Err(FamilyAttemptError::Binding {
                facts: self.terminal_facts(),
            });
        }
        self.events
            .send_item(
                Ok(ModelEvent::ResponseCompleted(sealed.response.clone())),
                true,
            )
            .await
    }
    /// Records transient retry diagnostics for the current request.
    pub(super) fn record_failure(
        &self,
        point: FailurePoint,
        phase: Option<&'static str>,
        refusal: Option<ProviderRefusal>,
        proven_unsent: bool,
        decline: Option<&'static str>,
    ) {
        self.core
            .record_failure(point, phase, refusal, proven_unsent, decline);
    }
    pub(super) fn core(&self) -> &FamilyAttemptCore {
        &self.core
    }
    /// Returns current conservative facts.
    #[must_use]
    pub fn terminal_facts(&self) -> TerminalFacts {
        self.core.terminal_facts()
    }
    /// Verifies private service admission.
    pub fn ensure_service_admitted(&self) -> Result<(), FamilyAttemptError<W>> {
        if self.core.is_service_admitted() {
            Ok(())
        } else {
            Err(self.observation(FamilyCoreError::NotAdmitted))
        }
    }
    /// Starts one physical generation.
    pub fn observe_physical_request_started(
        &self,
    ) -> Result<FamilyPhysicalRequestBinding, FamilyAttemptError<W>> {
        self.core
            .physical_request_started()
            .map_err(|source| self.observation(source))?;
        let generation = self.core.terminal_facts().physical_attempts();
        Ok(PhysicalRequestBinding::new(
            self.binding.clone(),
            generation,
        ))
    }
    /// Finishes a physical generation without logical success.
    pub fn observe_physical_request_finished(
        &self,
        outcome: PhysicalRequestOutcome,
    ) -> Result<(), FamilyAttemptError<W>> {
        self.core
            .physical_request_finished(outcome)
            .map_err(|source| self.observation(source))
    }
    /// Records exact provider acceptance from a dialect hook.
    pub fn observe_provider_accepted(&self) -> Result<(), FamilyAttemptError<W>> {
        self.core
            .observe_received_event(false)
            .map_err(|source| self.observation(source))
    }
    fn observation(&self, source: FamilyCoreError) -> FamilyAttemptError<W> {
        FamilyAttemptError::<W>::Observation {
            source,
            facts: self.core.terminal_facts(),
        }
    }
}

impl<W: FamilyWire> fmt::Debug for FamilyAttempt<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FamilyAttempt<W>")
            .field("binding", &self.binding)
            .field("context", &self.context)
            .field("events", &self.events)
            .field("facts", &self.terminal_facts())
            .finish_non_exhaustive()
    }
}

/// Checked successful terminal aggregate for one exact family attempt.
#[derive(Debug, PartialEq)]
pub struct FamilyAttemptResponse<W: FamilyWire> {
    binding: FamilyAttemptBinding,
    response: ModelResponse,
    request_id: ModelProviderRequestId,
    stop: W::Stop,
    facts: TerminalFacts,
}

impl<W: FamilyWire> FamilyAttemptResponse<W> {
    /// Seals one neutral projection as the sole successful terminal result.
    pub fn new(
        attempt: &FamilyAttempt<W>,
        projection: W::Projection,
        request_id: Option<ModelProviderRequestId>,
    ) -> Result<Self, FamilyAttemptError<W>> {
        attempt.ensure_service_admitted()?;
        let (response, stop) = W::into_parts(projection);
        let request_id = request_id
            .or_else(|| {
                response
                    .provider_request_id()
                    .and_then(|value| ModelProviderRequestId::new(value).ok())
            })
            .ok_or_else(|| FamilyAttemptError::Binding {
                facts: attempt.terminal_facts(),
            })?;
        if response.plan_digest() != attempt.binding.operation().plan()
            || response.provider_request_id() != Some(request_id.as_str())
        {
            return Err(FamilyAttemptError::<W>::Binding {
                facts: attempt.terminal_facts(),
            });
        }
        if (!W::HOSTED_EFFECTS && response_has_hosted_effect(&response))
            || response.validate_for_commit().is_err()
        {
            return Err(FamilyAttemptError::ServiceContract {
                facts: attempt.terminal_facts(),
            });
        }
        attempt
            .core
            .observe_received_event(response_has_hosted_effect(&response))
            .map_err(|source| attempt.observation(source))?;
        attempt
            .core
            .observe_after_emit(!response.output().is_empty());
        attempt
            .core
            .terminal_success()
            .map_err(|source| attempt.observation(source))?;
        let facts = attempt.terminal_facts();
        Ok(Self {
            binding: attempt.binding.clone(),
            response,
            request_id,
            stop,
            facts,
        })
    }
    /// Returns exact logical authority.
    #[must_use]
    pub const fn binding(&self) -> &FamilyAttemptBinding {
        &self.binding
    }
    /// Returns the canonical response.
    #[must_use]
    pub const fn response(&self) -> &ModelResponse {
        &self.response
    }
    /// Returns provider request attribution.
    #[must_use]
    pub const fn request_id(&self) -> &ModelProviderRequestId {
        &self.request_id
    }
    /// Returns typed family stop facts.
    #[must_use]
    pub const fn stop(&self) -> &W::Stop {
        &self.stop
    }
    /// Returns conservative physical facts.
    #[must_use]
    pub const fn facts(&self) -> TerminalFacts {
        self.facts
    }
}

/// Close the attempt before dropping the service, even if the caller drops
/// an unpolled future. A service destructor must not unwind through cleanup.
pub(crate) struct Admitted<F> {
    core: FamilyAttemptCore,
    future: Option<Pin<Box<F>>>,
}

impl<F> Admitted<F> {
    pub(crate) fn new(core: FamilyAttemptCore, future: F) -> Self {
        Self {
            core,
            future: Some(Box::pin(future)),
        }
    }

    fn close(&mut self) -> bool {
        self.core.close();
        let future = self.future.take();
        catch_unwind(AssertUnwindSafe(|| drop(future))).is_ok()
    }
}

impl<F: Future> Future for Admitted<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(future) = &mut self.future else {
            return Poll::Pending;
        };
        let result = future.as_mut().poll(cx);
        if result.is_ready() {
            self.core.close();
        }
        result
    }
}

impl<F> Drop for Admitted<F> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Privately admits and executes exactly one complete family operation.
pub async fn call_family_operation<W: FamilyWire, S>(
    service: &mut S,
    attempt: FamilyAttempt<W>,
) -> Result<FamilyAttemptResponse<W>, FamilyAttemptError<W>>
where
    S: Service<
            FamilyAttempt<W>,
            Response = FamilyAttemptResponse<W>,
            Error = FamilyAttemptError<W>,
        > + Send
        + 'static,
    S::Future:
        Future<Output = Result<FamilyAttemptResponse<W>, FamilyAttemptError<W>>> + Send + 'static,
{
    let cancellation = attempt.context.cancellation().clone();
    tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(FamilyAttemptError::Cancelled { facts: None }),
        result = poll_fn(|cx| catch_unwind(AssertUnwindSafe(|| service.poll_ready(cx)))
            .unwrap_or(Poll::Ready(Err(FamilyAttemptError::Unavailable)))) => result?,
    }
    if cancellation.is_cancelled() {
        return Err(FamilyAttemptError::Cancelled { facts: None });
    }
    let binding = attempt.binding.clone();
    let core = attempt.core.clone();
    core.admit(binding.operation().replay_safety())
        .map_err(|e| attempt.observation(e))?;
    let contract = || FamilyAttemptError::ServiceContract {
        facts: core.terminal_facts(),
    };
    let future = catch_unwind(AssertUnwindSafe(|| service.call(attempt))).map_err(|_| {
        core.close();
        contract()
    })?;
    let mut operation = Admitted::new(core.clone(), future);
    let mut cancelled = Box::pin(cancellation.cancelled());
    let mut remaining = 63;
    #[cfg(target_arch = "wasm32")]
    let mut timer = None;
    let result = poll_fn(|cx| {
        match catch_unwind(AssertUnwindSafe(|| Pin::new(&mut operation).poll(cx))) {
            Ok(Poll::Ready(result)) => return Poll::Ready(result),
            Err(_) => return Poll::Ready(Err(contract())),
            Ok(Poll::Pending) => {}
        }
        if remaining == 63 && cancelled.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        // Give cancellation a bounded chance to return transmission evidence.
        #[cfg(target_arch = "wasm32")]
        if timer
            .get_or_insert_with(|| {
                Box::pin(crate::exchange::time::sleep(
                    std::time::Duration::from_secs(3),
                ))
            })
            .as_mut()
            .poll(cx)
            .is_ready()
        {
            remaining = 0;
        }
        if remaining == 0 {
            return Poll::Ready(Err(FamilyAttemptError::Cancelled { facts: None }));
        }
        remaining -= 1;
        #[cfg(not(target_arch = "wasm32"))]
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
    if !operation.close() {
        return Err(contract());
    }
    let facts = core.terminal_facts();
    match result {
        Ok(response) if response.binding != binding => Err(FamilyAttemptError::Binding { facts }),
        Ok(response) if response.facts != facts || !facts.provider_accepted() => Err(contract()),
        Err(e) if cancellation.is_cancelled() && e.facts().is_none() => {
            Err(FamilyAttemptError::Cancelled { facts: Some(facts) })
        }
        other => other,
    }
}

fn event_has_visible_output(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::BlockStarted(_)
            | ModelEvent::TextDelta(_)
            | ModelEvent::ReasoningDelta(_)
            | ModelEvent::ToolInputDelta(_)
            | ModelEvent::CitationAdded(_)
            | ModelEvent::BlockCompleted(_)
    ) || matches!(event, ModelEvent::ResponseCompleted(response) if !response.output().is_empty())
}
fn event_has_hosted_effect(event: &ModelEvent) -> bool {
    match event {
        ModelEvent::BlockStarted(started) => match started.block() {
            BlockStart::ToolCall { owner, .. } => {
                matches!(owner, ToolExecutionOwner::ProviderHosted { .. })
            }
            BlockStart::Complete(ContentBlock::ToolCall(call)) => {
                matches!(call.owner(), ToolExecutionOwner::ProviderHosted { .. })
            }
            _ => false,
        },
        ModelEvent::ResponseCompleted(response) => response_has_hosted_effect(response),
        _ => false,
    }
}
fn response_has_hosted_effect(response: &ModelResponse) -> bool {
    response.output().iter().any(|item| item.blocks().iter().any(|block| matches!(block, ContentBlock::ToolCall(call) if matches!(call.owner(), ToolExecutionOwner::ProviderHosted { .. }))))
}

#[cfg(test)]
mod tests;
