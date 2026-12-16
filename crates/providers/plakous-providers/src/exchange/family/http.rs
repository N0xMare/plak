//! One-exchange HTTP/SSE host for one protocol family.

use crate::exchange::time::FamilyInstant as Instant;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::exchange::attempt::{ExchangeBreak, FailurePoint, PhysicalRequestOutcome};
use crate::exchange::{read_bounded_body, retry_phase, time_until};
use crate::transport::{
    CancellationToken as HttpCancellationToken, Failure as HttpFailure, Origin,
    Request as HttpRequest, StatusCode,
};
use plakous_model::ModelRetryDeclineReason as Decline;
use plakous_model::{
    Clock, IdGenerator, ModelEvent, ModelProviderRequestId, ModelResponse, ModelRetry,
    ModelTransportFault,
};
use tower_service::Service;

use super::{
    Client, FamilyAttempt, FamilyAttemptError, FamilyAttemptProtocolError, FamilyAttemptResponse,
    FamilyExchange, FamilyExchangeHooks, FamilyOperationBinding, FamilyWire, Generation,
    GenerationEnd, GenerationTransport, Reauthorization, Response, ResponseBody, RetryDelivery,
    RetryFailure, TransportRejection, transport_fault,
};

/// Credential-free, exact input to one family HTTP operation.
#[derive(Clone)]
pub struct PreparedFamilyHttpOperation<W: FamilyWire> {
    binding: FamilyOperationBinding,
    body: Arc<[u8]>,
    stream: W::StreamBinding,
}

impl<W: FamilyWire> PreparedFamilyHttpOperation<W> {
    /// Creates a complete family operation.
    #[must_use]
    pub fn new(
        binding: FamilyOperationBinding,
        body: impl Into<Arc<[u8]>>,
        stream: W::StreamBinding,
    ) -> Self {
        Self {
            binding,
            body: body.into(),
            stream,
        }
    }
    /// Returns exact attempt authority.
    #[must_use]
    pub const fn binding(&self) -> &FamilyOperationBinding {
        &self.binding
    }
    /// Returns credential-free request bytes.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.body
    }
    /// Returns exact stream grammar authority.
    #[must_use]
    pub const fn stream(&self) -> &W::StreamBinding {
        &self.stream
    }
}

impl<W: FamilyWire> fmt::Debug for PreparedFamilyHttpOperation<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedFamilyHttpOperation<W>")
            .field("binding", &self.binding)
            .field("body", &"<redacted>")
            .field("stream", &self.stream)
            .finish()
    }
}

/// Retry/effect facts exposed narrowly to provider error classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FamilyHttpSafety {
    /// Provider acceptance is possible or proven.
    pub provider_accepted: bool,
    /// Caller-visible output was delivered.
    pub visible_output: bool,
    /// Provider-hosted effects may have occurred.
    pub hosted_effects_possible: bool,
}

/// Provider-owned interpretation of a non-success response head.
pub struct FamilyHttpErrorHead<M> {
    /// Provider metadata retained for body classification.
    pub metadata: M,
    /// Conservative physical outcome for the status.
    pub outcome: PhysicalRequestOutcome,
    /// Whether the status itself proves acceptance.
    pub provider_accepted: bool,
}

/// Provider-owned interpretation of a response head.
pub enum FamilyHttpResponseHead<M> {
    /// Accepted SSE response with validated provider request attribution.
    Stream(ModelProviderRequestId),
    /// Accepted SSE response whose selected dialect derives request attribution in-band.
    StreamWithoutRequestId,
    /// Non-success response requiring bounded body classification.
    Error(FamilyHttpErrorHead<M>),
}

/// Narrow provider dialect hooks around the shared family exchange host.
pub trait FamilyHttpHooks<W: FamilyWire>: Clone + Send + Sync + 'static {
    /// Provider metadata retained between response-head and error-body handling.
    type ErrorMetadata: Send + 'static;

    /// Builds the exact authorized request after private attempt admission.
    fn build_request(
        &self,
        client: &Client,
        dial_origin: Origin,
        attempt: &FamilyAttempt<W>,
        operation: &PreparedFamilyHttpOperation<W>,
    ) -> Result<HttpRequest, FamilyAttemptProtocolError<W>>;

    /// Interprets status, headers, provider request ID, and content type.
    fn classify_response_head(
        &self,
        response: &Response,
    ) -> Result<FamilyHttpResponseHead<Self::ErrorMetadata>, FamilyAttemptProtocolError<W>>;

    /// Interprets a bounded provider error body.
    fn classify_error_response(
        &self,
        metadata: Self::ErrorMetadata,
        body: &[u8],
        safety: FamilyHttpSafety,
    ) -> FamilyAttemptProtocolError<W>;

    /// Interprets a provider-blind transport failure.
    fn classify_transport_failure(
        &self,
        failure: HttpFailure,
        request_id: Option<&str>,
    ) -> FamilyAttemptProtocolError<W>;

    /// Settles dispatch accounting from the exact exchange's transport proof.
    fn transport_failed(&self, _failure: HttpFailure) {}

    /// Supplies the provider-specific cancellation diagnostic.
    fn cancellation_error(&self) -> FamilyAttemptProtocolError<W>;

    /// Interprets family grammar errors that contain provider-owned payloads.
    fn classify_stream_error(&self, error: W::StreamError) -> FamilyAttemptProtocolError<W>;
}

/// Closed async hook run once after an HTTP 401 head, before the single
/// refresh-and-retry re-dispatch. It must force a credential refresh and
/// return the dialect hooks carrying the renewed grant. Not part of the host
/// behavior identity: it changes no wire byte of any dispatch.
pub type FamilyCredentialRejectedFn<W, H> = for<'a> fn(
    &'a H,
) -> Pin<
    Box<dyn Future<Output = Result<H, FamilyAttemptProtocolError<W>>> + Send + 'a>,
>;

/// Re-authorizes the same sealed route and credential before each retried
/// physical request. Workflows retry only requests proven unsent.
pub type FamilyRedispatchFn<W, H> = for<'a> fn(
    &'a H,
) -> Pin<
    Box<dyn Future<Output = Result<H, FamilyAttemptProtocolError<W>>> + Send + 'a>,
>;

/// An immutable HTTP client and its exact, family-specific dispatch policy.
#[derive(Clone)]
pub struct HttpService<P> {
    pub(crate) client: Client,
    pub(crate) policy: P,
}

/// Service for wires projecting transport observations directly to model events.
pub type FamilyHttpAttemptService<W, H> = HttpService<CanonicalHttp<W, H>>;

/// A canonical wire's exact operation and credential renewal hooks.
#[derive(Clone)]
pub struct CanonicalHttp<W: FamilyWire, H> {
    dial_origin: Origin,
    operation: PreparedFamilyHttpOperation<W>,
    hooks: H,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    timeout: Duration,
    max_error_body_bytes: usize,
    credential_rejected: Option<FamilyCredentialRejectedFn<W, H>>,
    redispatch: Option<FamilyRedispatchFn<W, H>>,
    turn_rooted: bool,
}

impl<W: FamilyWire, H: FamilyHttpHooks<W>> FamilyHttpAttemptService<W, H> {
    /// Creates a fresh service with explicit bounded transport policy.
    ///
    /// `timeout` bounds each physical exchange up to its response head; the
    /// streamed body is bounded only by the client's per-pull idle limit.
    #[must_use]
    pub fn new(
        client: Client,
        dial_origin: Origin,
        operation: PreparedFamilyHttpOperation<W>,
        hooks: H,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        timeout: Duration,
        max_error_body_bytes: usize,
        turn_rooted: bool,
    ) -> Self {
        Self {
            client,
            policy: CanonicalHttp {
                dial_origin,
                operation,
                hooks,
                clock,
                ids,
                timeout,
                max_error_body_bytes,
                credential_rejected: None,
                redispatch: if W::BUILD_REVALIDATES_RETRY {
                    Some(unchanged_hooks::<W, H>)
                } else {
                    None
                },
                turn_rooted,
            },
        }
    }

    /// Enables ordinary-turn retry when `build_request` revalidates every generation.
    #[must_use]
    pub const fn with_turn_retry(mut self) -> Self {
        self.policy.turn_rooted = true;
        self
    }

    /// Installs the credential-rejection hook that enables one
    /// refresh-and-retry after an HTTP 401 head.
    #[must_use]
    pub const fn with_credential_rejected(
        mut self,
        credential_rejected: FamilyCredentialRejectedFn<W, H>,
    ) -> Self {
        self.policy.credential_rejected = Some(credential_rejected);
        self
    }

    /// Enables revalidated retries, restricted to unsent requests for workflows.
    #[must_use]
    pub const fn with_retry(mut self, redispatch: FamilyRedispatchFn<W, H>) -> Self {
        self.policy.redispatch = Some(redispatch);
        self
    }
}

impl<W: FamilyWire, H: FamilyHttpHooks<W>> Service<FamilyAttempt<W>>
    for FamilyHttpAttemptService<W, H>
{
    type Response = FamilyAttemptResponse<W>;
    type Error = FamilyAttemptError<W>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, attempt: FamilyAttempt<W>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move {
            attempt.ensure_service_admitted()?;
            let policy = &service.policy;
            if attempt.binding().operation() != policy.operation.binding() {
                return Err(FamilyAttemptError::<W>::Binding {
                    facts: attempt.terminal_facts(),
                });
            }
            let timeout = attempt
                .context()
                .dispatch_timeout()
                .map_or(policy.timeout, |budget| policy.timeout.min(budget));
            let hard_deadline = attempt
                .context()
                .deadline()
                .map(|deadline| Instant::now() + time_until(deadline, policy.clock.now()));
            let host = FamilyExchange {
                timeout,
                hard_deadline,
                turn_rooted: policy.turn_rooted,
                redispatch_available: policy.redispatch.is_some(),
                retry_delivery: RetryDelivery::BeforeDelay,
            };
            let cancellation = attempt.context().cancellation().clone();
            service.run(host, attempt, cancellation).await
        })
    }
}

pub(crate) struct HttpGeneration<P, A> {
    pub(crate) service: HttpService<P>,
    pub(crate) attempt: A,
    timeout: Duration,
    hard_deadline: Option<Instant>,
    provider_deadline_replayed: bool,
}

impl<P> HttpService<P> {
    // Do not allow a cancellation point between final authorization and the
    // first transport poll. Only transport proof can settle the spent lease.
    #[cfg(feature = "responses")]
    pub(crate) async fn send_guarded<G, E>(
        &self,
        transport: GenerationTransport,
        request: HttpRequest,
        cancellation: &plakous_model::CancellationToken,
        mut guard: G,
        revalidate: impl FnOnce(&mut G) -> Result<(), E>,
        settle: Option<fn(&mut G, HttpFailure)>,
    ) -> Result<super::AuthorizedHead, E> {
        revalidate(&mut guard)?;
        let head = transport
            .send_authorized(&self.client, request, cancellation)
            .await;
        if let super::AuthorizedHead::Ready(Err(failure)) = &head
            && let Some(settle) = settle
        {
            settle(&mut guard, *failure);
        }
        Ok(head)
    }

    pub(crate) async fn run<A>(
        self,
        host: FamilyExchange,
        attempt: A,
        cancellation: plakous_model::CancellationToken,
    ) -> <HttpGeneration<P, A> as FamilyExchangeHooks>::Result
    where
        HttpGeneration<P, A>: FamilyExchangeHooks,
    {
        let mut generation = HttpGeneration {
            service: self,
            attempt,
            timeout: host.timeout,
            hard_deadline: host.hard_deadline,
            provider_deadline_replayed: false,
        };
        host.run(&mut generation, &cancellation).await
    }
}

type CanonicalGeneration<W, H> = HttpGeneration<CanonicalHttp<W, H>, FamilyAttempt<W>>;

#[cfg(feature = "responses")]
pub(crate) enum PreflightFailure<E> {
    Rejected(E),
    Cancelled,
    Deadline,
}

/// Even constructing the preflight future may start work, so check both
/// bounds before asking a dialect for a fresh credential or lease.
#[cfg(feature = "responses")]
pub(crate) async fn preflight<T, E, F: Future<Output = Result<T, E>>>(
    cancellation: &plakous_model::CancellationToken,
    deadline: Instant,
    start: impl FnOnce() -> F,
) -> Result<T, PreflightFailure<E>> {
    if cancellation.is_cancelled() {
        return Err(PreflightFailure::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(PreflightFailure::Deadline);
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(PreflightFailure::Cancelled),
        () = crate::exchange::time::sleep_until(deadline) => Err(PreflightFailure::Deadline),
        result = start() => result.map_err(PreflightFailure::Rejected),
    }
}

type HttpResult<W> = Result<FamilyAttemptResponse<W>, FamilyAttemptError<W>>;

#[allow(
    clippy::large_enum_variant,
    reason = "one terminal is moved out without allocating the successful response"
)]
pub(crate) enum HttpTerminal<W: FamilyWire> {
    Finished(HttpResult<W>),
    Deferred(FamilyAttemptProtocolError<W>),
}

impl<W: FamilyWire, H: FamilyHttpHooks<W>> FamilyExchangeHooks for CanonicalGeneration<W, H> {
    type Result = HttpResult<W>;
    type Terminal = HttpTerminal<W>;

    fn ledger(&self) -> &crate::exchange::attempt::PhysicalRequestLedger {
        self.attempt.ledger()
    }

    fn dispatch_fence(&self) -> Option<&plakous_model::ModelDispatchFence> {
        self.attempt.context().dispatch_fence()
    }

    async fn exchange(&mut self, generation: Generation) -> GenerationEnd<Self::Terminal> {
        match self.exchange_one(generation).await {
            Ok(end) => end,
            Err(error) => GenerationEnd::Finished(HttpTerminal::Finished(Err(error))),
        }
    }

    async fn announce_retry(&mut self, retry: ModelRetry) -> bool {
        self.attempt.events_mut().send_retry(retry).await.is_ok()
    }

    async fn reauthorize(&mut self, renew: bool) -> Reauthorization {
        let service = &mut self.service.policy;
        let hook = if renew {
            service.credential_rejected
        } else {
            service.redispatch
        };
        let Some(hook) = hook else {
            return Reauthorization::End;
        };
        let started = Instant::now();
        let cancellation = self.attempt.context().cancellation();
        let bound = self
            .attempt
            .context()
            .deadline()
            .map_or(self.timeout, |deadline| {
                time_until(deadline, service.clock.now()).min(self.timeout)
            });
        if bound.is_zero() {
            return Reauthorization::End;
        }
        // Dropping the bounded refresh leaves the claimed-refresh store's
        // durable Unknown fence in place and never detaches provider I/O.
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Reauthorization::Cancelled,
            () = crate::exchange::time::sleep(bound) => Reauthorization::End,
            result = hook(&service.hooks) => match result {
                Ok(refreshed) if !cancellation.is_cancelled() => {
                    service.hooks = refreshed;
                    Reauthorization::Send(Some(started))
                }
                Ok(_) => Reauthorization::Cancelled,
                Err(_) => Reauthorization::End,
            },
        }
    }

    async fn finish(&mut self, terminal: Self::Terminal, _deferred: bool) -> Self::Result {
        match terminal {
            HttpTerminal::Finished(result) => result,
            HttpTerminal::Deferred(error) => emit_error(&mut self.attempt, error).await,
        }
    }

    fn cancelled(&mut self) -> Self::Result {
        Err(FamilyAttemptError::Cancelled {
            facts: Some(self.attempt.terminal_facts()),
        })
    }

    async fn deadline(&mut self, terminal: Self::Terminal) -> Self::Result {
        self.finish(terminal, true).await
    }
}

impl<W: FamilyWire, H: FamilyHttpHooks<W>> CanonicalGeneration<W, H> {
    async fn exchange_one(
        &mut self,
        generation: Generation,
    ) -> Result<GenerationEnd<HttpTerminal<W>>, FamilyAttemptError<W>> {
        let service = &self.service.policy;
        let attempt = &mut self.attempt;
        let client = &self.service.client;
        let hooks = &service.hooks;
        let operation = &service.operation;
        let dial_origin = &service.dial_origin;
        if attempt.context().cancellation().is_cancelled() {
            return Err(FamilyAttemptError::<W>::Cancelled {
                facts: Some(attempt.terminal_facts()),
            });
        }
        let physical = attempt.observe_physical_request_started()?;
        if !attempt.authorize_generation(&physical)? {
            return finish_error(
                attempt,
                PhysicalRequestOutcome::DefiniteRejection,
                FamilyAttemptProtocolError::<W>::new(format!(
                    "{} authorization generation mismatch",
                    W::NAME
                )),
            )
            .await;
        }
        let request = match hooks.build_request(client, dial_origin.clone(), attempt, operation) {
            Ok(request) => request,
            Err(error) => {
                return finish_error(attempt, PhysicalRequestOutcome::DefiniteRejection, error)
                    .await;
            }
        };
        let request_log = RetryFailure::request_log(&request);
        let transport = GenerationTransport::new(&generation, self.hard_deadline).for_round(
            attempt.context().ordinary_round(),
            None,
            attempt.context().dispatch_fence(),
            attempt.context().dispatch_parking(),
        );
        let cancellation = transport.cancellation().clone();
        let exchanged = transport
            .send(client, request, attempt.context().cancellation())
            .await;
        let response = match exchanged.value {
            Ok(response) => response,
            Err(failure) => {
                hooks.transport_failed(failure);
                let outcome = if failure.transmission().peer_cannot_have_acted() {
                    PhysicalRequestOutcome::DefiniteRejection
                } else {
                    PhysicalRequestOutcome::AmbiguousPostSend
                };
                if exchanged.cancelled && outcome == PhysicalRequestOutcome::DefiniteRejection {
                    attempt.observe_physical_request_finished(outcome)?;
                    return Err(FamilyAttemptError::<W>::Cancelled {
                        facts: Some(attempt.terminal_facts()),
                    });
                }
                if exchanged.cancelled {
                    return finish_error(attempt, outcome, hooks.cancellation_error()).await;
                }
                let error = hooks
                    .classify_transport_failure(failure, None)
                    .with_exchange_break(ExchangeBreak::Transport);
                attempt.observe_physical_request_finished(outcome)?;
                return Ok(retry_or_end(
                    error,
                    RetryFailure::transport(failure, TransportRejection::from_failure(failure)),
                    request_log,
                ));
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(&crate::transport::HeaderName::from_static("retry-after"))
            .and_then(|value| value.to_str().ok())
            .and_then(crate::exchange::attempt::retry_after_seconds);
        let retry_disabled = crate::transport::retry_disabled(response.headers());
        match hooks.classify_response_head(&response) {
            Err(error) => {
                let _ = response.into_body().close().await;
                attempt.observe_provider_accepted()?;
                return finish_error(attempt, PhysicalRequestOutcome::AcceptedDisconnect, error)
                    .await;
            }
            Ok(FamilyHttpResponseHead::Error(head)) => {
                if head.provider_accepted {
                    attempt.observe_provider_accepted()?;
                }
                let body = read_bounded_body(
                    response.into_body(),
                    attempt.context().cancellation(),
                    &cancellation,
                    service.max_error_body_bytes,
                )
                .await;
                let body = match body {
                    Ok(body) => body,
                    Err(failure) => {
                        return finish_error(
                            attempt,
                            head.outcome,
                            hooks
                                .classify_transport_failure(failure, None)
                                .with_exchange_break(ExchangeBreak::Transport),
                        )
                        .await;
                    }
                };
                let outcome = head.outcome;
                let error = hooks.classify_error_response(head.metadata, &body, safety(attempt));
                let usage_limit = crate::exchange::attempt::body_reports_usage_limit(&body);
                let error = if usage_limit {
                    error.with_usage_limit()
                } else {
                    error
                };
                let refused =
                    outcome == PhysicalRequestOutcome::DefiniteRejection && !head.provider_accepted;
                attempt.observe_physical_request_finished(outcome)?;
                // The status ends this request whether or not a retry follows;
                // a retry evaluation overwrites it with its decision.
                attempt.record_failure(
                    if refused {
                        FailurePoint::Refused
                    } else {
                        FailurePoint::AfterSend
                    },
                    Some(plakous_model::ModelRetryPhase::ResponseHead.as_str()),
                    error.refusal(),
                    false,
                    None,
                );
                if error.usage_limit() || (retry_disabled && !W::STATUS_RETRY_DECLINE_NOTICE) {
                    return Ok(GenerationEnd::Finished(HttpTerminal::Deferred(error)));
                }
                if status == StatusCode::UNAUTHORIZED
                    && refused
                    && !retry_disabled
                    && service.turn_rooted
                {
                    return Ok(
                        if attempt.terminal_facts().replay_safety()
                            == crate::exchange::attempt::ReplaySafety::ServerEffect
                        {
                            GenerationEnd::Finished(HttpTerminal::Deferred(error))
                        } else {
                            GenerationEnd::Renew(HttpTerminal::Deferred(error))
                        },
                    );
                }
                let advice = error
                    .retry_after()
                    .map(|advice| Duration::from_millis(advice.as_millis()))
                    .or(retry_after);
                let failure = RetryFailure::status(
                    status.as_u16(),
                    refused,
                    advice,
                    error.message().to_owned(),
                )
                .map(|failure| {
                    if retry_disabled {
                        failure.with_decline(Decline::RetryDisabled)
                    } else {
                        failure
                    }
                });
                Ok(retry_or_end(error, failure, request_log))
            }
            Ok(
                head @ (FamilyHttpResponseHead::Stream(_)
                | FamilyHttpResponseHead::StreamWithoutRequestId),
            ) => {
                attempt.observe_provider_accepted()?;
                let request_id = match head {
                    FamilyHttpResponseHead::Stream(request_id) => Some(request_id),
                    _ => None,
                };
                let interrupted = match stream_response(
                    response.into_body(),
                    operation,
                    hooks,
                    request_id,
                    Arc::clone(&service.clock),
                    Arc::clone(&service.ids),
                    cancellation,
                    attempt,
                )
                .await
                {
                    StreamOutcome::<W>::Finished(result) => {
                        return Ok(GenerationEnd::Finished(HttpTerminal::Finished(result)));
                    }
                    StreamOutcome::<W>::Interrupted(interrupted) => interrupted,
                };
                attempt.observe_physical_request_finished(
                    PhysicalRequestOutcome::AcceptedDisconnect,
                )?;
                let mut failure = RetryFailure::interrupted(
                    interrupted.fault,
                    interrupted.detail,
                    interrupted.delivered,
                    interrupted.loss,
                )
                .with_phase(
                    interrupted
                        .loss
                        .transport_phase
                        .or(Some(plakous_model::ModelRetryPhase::ResponseBody)),
                );
                if W::PROVIDER_DEADLINE_REPLAY_ONCE
                    && matches!(
                        interrupted
                            .error
                            .http_status()
                            .map(plakous_model::ModelHttpStatus::get),
                        Some(408 | 504)
                    )
                    && interrupted.error.refusal()
                        == Some(crate::exchange::attempt::ProviderRefusal::Deadline)
                {
                    failure =
                        failure.with_refusal(crate::exchange::attempt::ProviderRefusal::Deadline);
                    if self.provider_deadline_replayed {
                        failure = failure.with_decline(Decline::Budget);
                    }
                    self.provider_deadline_replayed = true;
                }
                if retry_disabled {
                    failure = failure.with_decline(Decline::RetryDisabled);
                }
                Ok(retry_or_end(interrupted.error, Some(failure), request_log))
            }
        }
    }
}

fn retry_or_end<W: FamilyWire>(
    error: FamilyAttemptProtocolError<W>,
    failure: Option<RetryFailure>,
    request_log: (String, String, usize),
) -> GenerationEnd<HttpTerminal<W>> {
    let terminal = HttpTerminal::Deferred(error);
    match failure {
        Some(failure) => GenerationEnd::Retry {
            terminal,
            failure: failure.with_request(request_log),
        },
        None => GenerationEnd::Finished(terminal),
    }
}

async fn stream_response<W: FamilyWire, H: FamilyHttpHooks<W>>(
    mut body: ResponseBody,
    operation: &PreparedFamilyHttpOperation<W>,
    hooks: &H,
    request_id: Option<ModelProviderRequestId>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    cancellation: HttpCancellationToken,
    attempt: &mut FamilyAttempt<W>,
) -> StreamOutcome<W> {
    let mut progress = StreamProgress::default();
    let finished = stream_body(
        &mut body,
        operation,
        hooks,
        request_id.as_ref(),
        clock,
        ids,
        &cancellation,
        attempt,
        &mut progress,
    )
    .await;
    match finished {
        Ok(response) => StreamOutcome::<W>::Finished(Ok(response)),
        Err(StreamBreak::<W>::Failed(error)) => {
            #[cfg(target_arch = "wasm32")]
            if attempt.context().cancellation().is_cancelled() {
                // Delivery can observe cancellation before the next body pull
                // carries it to the gateway.
                cancellation.cancel();
                let _ = body.close().await;
            }
            StreamOutcome::<W>::Finished(Err(error))
        }
        Err(StreamBreak::<W>::Closing(error)) => {
            let _ = body.close().await;
            StreamOutcome::<W>::Finished(
                finish_error(attempt, PhysicalRequestOutcome::AcceptedDisconnect, error).await,
            )
        }
        Err(StreamBreak::<W>::Interrupted {
            error,
            fault,
            detail,
        }) => {
            let _ = body.close().await;
            StreamOutcome::<W>::Interrupted(Interrupted {
                detail,
                error,
                fault,
                delivered: progress.delivered,
                loss: progress.loss,
            })
        }
    }
}

/// How one accepted response stream ended.
#[allow(
    clippy::large_enum_variant,
    reason = "returned once per physical stream and matched immediately; never stored"
)]
enum StreamOutcome<W: FamilyWire> {
    /// The logical attempt ended, successfully or not.
    Finished(Result<FamilyAttemptResponse<W>, FamilyAttemptError<W>>),
    /// The stream broke transiently; the physical request is still open.
    Interrupted(Interrupted<W>),
}

/// A transient break of an accepted response stream.
struct Interrupted<W: FamilyWire> {
    error: FamilyAttemptProtocolError<W>,
    fault: ModelTransportFault,
    detail: String,
    delivered: bool,
    loss: plakous_model::ModelRetryLoss,
}

/// What the stream of one physical request has delivered so far.
#[derive(Default)]
struct StreamProgress {
    delivered: bool,
    /// Answer text, a refusal, a citation or a tool call has streamed.
    answer_started: bool,
    loss: plakous_model::ModelRetryLoss,
}

/// Whether an event starts answer output, as against reasoning or metadata.
fn event_starts_answer(event: &ModelEvent) -> bool {
    match event {
        ModelEvent::BlockStarted(started) => !matches!(
            started.block(),
            plakous_model::BlockStart::Reasoning { .. }
                | plakous_model::BlockStart::ReasoningPending { .. }
                | plakous_model::BlockStart::Complete(plakous_model::ContentBlock::Reasoning(_))
        ),
        ModelEvent::TextDelta(_) | ModelEvent::ToolInputDelta(_) | ModelEvent::CitationAdded(_) => {
            true
        }
        _ => false,
    }
}

enum StreamBreak<W: FamilyWire> {
    /// Close the body, then end the attempt with this failure.
    Closing(FamilyAttemptProtocolError<W>),
    Failed(FamilyAttemptError<W>),
    Interrupted {
        error: FamilyAttemptProtocolError<W>,
        fault: ModelTransportFault,
        detail: String,
    },
}

impl<W: FamilyWire> From<FamilyAttemptError<W>> for StreamBreak<W> {
    fn from(error: FamilyAttemptError<W>) -> Self {
        Self::Failed(error)
    }
}

/// A provider error event naming a transient refusal mid-stream.
const fn stream_refusal_fault<W: FamilyWire>(
    error: &FamilyAttemptProtocolError<W>,
) -> Option<ModelTransportFault> {
    match error.refusal() {
        Some(crate::exchange::attempt::ProviderRefusal::Overloaded) => {
            Some(ModelTransportFault::Overloaded)
        }
        Some(crate::exchange::attempt::ProviderRefusal::RateLimit) => {
            Some(ModelTransportFault::RateLimited)
        }
        Some(crate::exchange::attempt::ProviderRefusal::Deadline)
            if W::PROVIDER_DEADLINE_REPLAY_ONCE
                && match error.http_status() {
                    Some(status) => matches!(status.get(), 408 | 504),
                    None => false,
                } =>
        {
            Some(ModelTransportFault::Timeout)
        }
        _ => None,
    }
}

async fn stream_body<W: FamilyWire, H: FamilyHttpHooks<W>>(
    body: &mut ResponseBody,
    operation: &PreparedFamilyHttpOperation<W>,
    hooks: &H,
    request_id: Option<&ModelProviderRequestId>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    cancellation: &HttpCancellationToken,
    attempt: &mut FamilyAttempt<W>,
    progress: &mut StreamProgress,
) -> Result<FamilyAttemptResponse<W>, StreamBreak<W>> {
    use super::StreamFailure as Break;

    let mut projector =
        match W::projector(operation.stream().clone(), request_id.cloned(), clock, ids) {
            Ok(projector) => projector,
            Err(error) => {
                return finish_error(
                    attempt,
                    PhysicalRequestOutcome::AcceptedDisconnect,
                    hooks.classify_stream_error(error),
                )
                .await
                .map_err(StreamBreak::<W>::from);
            }
        };
    let mut terminal = None;
    let mut sink = ModelSink {
        attempt,
        progress,
        terminal: &mut terminal,
    };
    match super::drive_stream::<ModelResponse, W, _>(body, cancellation, &mut projector, &mut sink)
        .await
    {
        Ok(()) => (),
        Err(Break::Delivery(error)) => return Err(error.into()),
        Err(Break::Cancelled | Break::Deadline) => {
            return Err(StreamBreak::Closing(hooks.cancellation_error()));
        }
        Err(Break::Decode(error)) => {
            let usage_limit = W::usage_limit(&error);
            let in_band = W::in_band_server_error(&error);
            let error = hooks.classify_stream_error(error);
            let error = if usage_limit {
                error.with_usage_limit()
            } else if in_band == Some(super::InBandServerError::Overloaded)
                && error.refusal().is_none()
            {
                error.with_refusal(crate::exchange::attempt::ProviderRefusal::Overloaded)
            } else {
                error
            };
            let fault = stream_refusal_fault(&error).or_else(|| {
                (in_band == Some(super::InBandServerError::BeforeAnswer)
                    && !usage_limit
                    && !progress.answer_started)
                    .then_some(ModelTransportFault::ServerError)
            });
            if let Some(fault) = fault {
                return Err(StreamBreak::<W>::Interrupted {
                    detail: error.message().to_owned(),
                    error,
                    fault,
                });
            }
            if let Some(refusal) = error.refusal() {
                attempt.record_failure(
                    FailurePoint::MidStream,
                    Some(plakous_model::ModelRetryPhase::ResponseBody.as_str()),
                    Some(refusal),
                    false,
                    None,
                );
            }
            return Err(StreamBreak::<W>::Closing(error));
        }
        Err(Break::Transport(failure)) => {
            progress.loss.transport_phase = retry_phase(failure.phase());
            let error = hooks
                .classify_transport_failure(failure, request_id.map(ModelProviderRequestId::as_str))
                .with_exchange_break(ExchangeBreak::Transport);
            if let Some(fault) = transport_fault(failure) {
                return Err(StreamBreak::<W>::Interrupted {
                    detail: format!("{failure:?}"),
                    error,
                    fault,
                });
            }
            return finish_error(attempt, PhysicalRequestOutcome::AcceptedDisconnect, error)
                .await
                .map_err(StreamBreak::<W>::from);
        }
        Err(Break::Finish(error)) => {
            let error = hooks
                .classify_stream_error(error)
                .with_exchange_break(ExchangeBreak::Transport);
            return Err(StreamBreak::<W>::Interrupted {
                detail: error.message().to_owned(),
                error,
                fault: ModelTransportFault::EndOfStream,
            });
        }
    }
    let Some(request_id) = W::request_id(&projector) else {
        return finish_error(
            attempt,
            PhysicalRequestOutcome::AcceptedDisconnect,
            FamilyAttemptProtocolError::<W>::new(format!(
                "{} stream omitted provider request attribution",
                W::NAME
            )),
        )
        .await
        .map_err(StreamBreak::<W>::from);
    };
    let projection = match W::projection(projector) {
        Ok(projection) => projection,
        Err(error) => {
            return finish_error(
                attempt,
                PhysicalRequestOutcome::AcceptedDisconnect,
                hooks.classify_stream_error(error),
            )
            .await
            .map_err(StreamBreak::<W>::from);
        }
    };
    if W::PROJECTOR_TERMINAL && terminal.is_none() {
        return Err(StreamBreak::Interrupted {
            error: FamilyAttemptProtocolError::new(format!(
                "{} stream omitted terminal response",
                W::NAME
            ))
            .with_exchange_break(ExchangeBreak::Transport),
            fault: ModelTransportFault::EndOfStream,
            detail: format!("{} stream omitted terminal response", W::NAME),
        });
    }
    let sealed = FamilyAttemptResponse::new(attempt, projection, Some(request_id))?;
    attempt.publish_terminal(&sealed).await?;
    Ok(sealed)
}

struct ModelSink<'a, W: FamilyWire> {
    attempt: &'a mut FamilyAttempt<W>,
    terminal: &'a mut Option<ModelResponse>,
    progress: &'a mut StreamProgress,
}

impl<W: FamilyWire> super::StreamSink<ModelEvent> for ModelSink<'_, W> {
    type Error = FamilyAttemptError<W>;
    const CANCEL_FIRST: bool = false;
    fn cancellation(&self) -> &plakous_model::CancellationToken {
        self.attempt.context().cancellation()
    }

    async fn deliver(
        &mut self,
        events: Vec<ModelEvent>,
        completed_items: Option<u64>,
    ) -> Result<(), Self::Error> {
        let Self {
            attempt,
            progress,
            terminal,
        } = self;
        for event in events {
            progress.loss.observe(&event);
            progress.answer_started |= event_starts_answer(&event);
            match event {
                ModelEvent::ResponseCompleted(response) => {
                    if !W::PROJECTOR_TERMINAL {
                        return Err(protocol(
                            attempt,
                            FamilyAttemptProtocolError::new(format!(
                                "{} projector emitted terminal authority",
                                W::NAME
                            )),
                        ));
                    }
                    if terminal.replace(response).is_some() {
                        return Err(protocol(
                            attempt,
                            FamilyAttemptProtocolError::<W>::new(format!(
                                "{} stream emitted two terminals",
                                W::NAME
                            )),
                        ));
                    }
                }
                _ if terminal.is_some() => {
                    return Err(protocol(
                        attempt,
                        FamilyAttemptProtocolError::<W>::new(format!(
                            "{} event followed terminal",
                            W::NAME
                        )),
                    ));
                }
                event => {
                    attempt.events_mut().send(event).await?;
                    progress.delivered = true;
                }
            }
        }
        if let Some(completed_items) = completed_items {
            progress.loss.completed_items = completed_items;
        }
        Ok(())
    }
}

async fn finish_error<W: FamilyWire, T>(
    attempt: &mut FamilyAttempt<W>,
    outcome: PhysicalRequestOutcome,
    source: FamilyAttemptProtocolError<W>,
) -> Result<T, FamilyAttemptError<W>> {
    attempt.observe_physical_request_finished(outcome)?;
    emit_error(attempt, source).await
}

/// Emits one terminal observation for an already-finished physical request.
async fn emit_error<W: FamilyWire, T>(
    attempt: &mut FamilyAttempt<W>,
    source: FamilyAttemptProtocolError<W>,
) -> Result<T, FamilyAttemptError<W>> {
    let facts = attempt.terminal_facts();
    let source = source.with_terminal_facts(facts);
    match attempt.events_mut().send_error(source.clone()).await {
        Ok(()) => Err(FamilyAttemptError::<W>::Protocol { source, facts }),
        Err(error) => Err(error),
    }
}

fn protocol<W: FamilyWire>(
    attempt: &FamilyAttempt<W>,
    source: FamilyAttemptProtocolError<W>,
) -> FamilyAttemptError<W> {
    FamilyAttemptError::<W>::protocol(source, attempt.terminal_facts())
}

fn safety<W: FamilyWire>(attempt: &FamilyAttempt<W>) -> FamilyHttpSafety {
    let facts = attempt.terminal_facts();
    FamilyHttpSafety {
        provider_accepted: facts.provider_acceptance()
            != crate::exchange::attempt::ProviderAcceptance::NotAccepted,
        visible_output: facts.visible_output(),
        hosted_effects_possible: facts.hosted_effects_possible(),
    }
}

fn unchanged_hooks<W: FamilyWire, H: FamilyHttpHooks<W>>(
    hooks: &H,
) -> Pin<Box<dyn Future<Output = Result<H, FamilyAttemptProtocolError<W>>> + Send + '_>> {
    Box::pin(std::future::ready(Ok(hooks.clone())))
}

#[cfg(test)]
mod tests;
