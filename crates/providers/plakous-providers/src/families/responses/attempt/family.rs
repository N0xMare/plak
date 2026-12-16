//! Responses' raw terminal and observation hooks for the shared exchange.

use std::future::{Future, ready};

use crate::exchange::attempt::PhysicalRequestLedger;
use crate::exchange::family::{
    FamilyExchangeHooks, Generation, GenerationEnd, Reauthorization, RetryFailure,
    TransportRejection, transport_fault,
};
use crate::exchange::retry_phase;
use crate::exchange::time::{self, FamilyInstant as Instant};
use plakous_model::{ModelRetry, ModelRetryDeclineReason, ModelRetryPhase, ModelTransportFault};

use super::dispatch::{AttemptResult, execute_admitted, refusal_status, status_outcome};
use super::{
    Arc, Client, PhysicalRequestOutcome, ResponsesAttempt, ResponsesAttemptDialectData,
    ResponsesAttemptError, ResponsesAttemptResponse, ResponsesAuthorizationAdapter,
    ResponsesFamilyStreamError, ResponsesHttpStatusClass, ResponsesObservation, StatusCode,
    StreamProgress,
};

pub(super) struct ResponsesExchange<D, G> {
    pub(super) client: Client,
    pub(super) dialect: Arc<D>,
    pub(super) data: ResponsesAttemptDialectData,
    pub(super) authorization: ResponsesAuthorizationAdapter<D, G>,
    pub(super) attempt: ResponsesAttempt,
}

impl<D: Send + Sync + 'static, G: Send + 'static> FamilyExchangeHooks for ResponsesExchange<D, G> {
    type Result = AttemptResult;
    type Terminal = AttemptResult;

    fn ledger(&self) -> &PhysicalRequestLedger {
        self.attempt.core.observations_ref()
    }

    fn dispatch_fence(&self) -> Option<&plakous_model::ModelDispatchFence> {
        self.attempt.dispatch_fence.as_ref()
    }

    async fn exchange(&mut self, generation: Generation) -> GenerationEnd<Self::Terminal> {
        let attempt = &mut self.attempt;
        attempt.deadline = time::to_model(generation.deadline);
        attempt.stream.physical_started = Some(time::to_model(generation.started));
        let (terminal, request_log) = execute_admitted(
            &self.client,
            self.dialect.as_ref(),
            self.data.clone(),
            self.authorization,
            attempt,
            generation,
        )
        .await;
        if let Err(ResponsesAttemptError::HttpStatus {
            retry_disabled: true,
            ..
        }) = &terminal
        {
            attempt.stream.retry_disabled = true;
        }
        if attempt.retry_permitted
            && matches!(
                &terminal,
                Err(ResponsesAttemptError::HttpStatus {
                    status: StatusCode::UNAUTHORIZED,
                    class: ResponsesHttpStatusClass::Authentication,
                    retry_disabled: false,
                    ..
                })
            )
        {
            return GenerationEnd::Renew(terminal);
        }
        let stream = attempt.stream;
        let failure = match &terminal {
            Ok(_) => stream
                .refused_in_band
                .map(|fault| stream_failure(stream, fault, format!("in-band refusal ({fault})"))),
            Err(error) => retry_failure(error, stream),
        };
        let Some(mut failure) = failure else {
            return GenerationEnd::Finished(terminal);
        };
        if stream.retry_disabled {
            failure = failure.with_decline(ModelRetryDeclineReason::RetryDisabled);
        }
        if let Some(request) = request_log {
            failure = failure.with_request(request);
        }
        GenerationEnd::Retry { terminal, failure }
    }

    async fn announce_retry(&mut self, retry: ModelRetry) -> bool {
        if let Some(sender) = &self.attempt.observations {
            if retry.loss().declined_reason.is_some() {
                let _ = sender.try_send(ResponsesObservation::Retry(retry));
            } else {
                let _ = sender.send(ResponsesObservation::Retry(retry)).await;
            }
        }
        true
    }

    async fn reauthorize(&mut self, renew: bool) -> Reauthorization {
        if !renew {
            // Each new preflight obtains fresh authority rather than reusing a lease.
            return Reauthorization::Send(None);
        }
        let Some(hook) = self.authorization.credential_rejected else {
            return Reauthorization::End;
        };
        let attempt = &self.attempt;
        let started = Instant::now();
        let deadline = started
            .checked_add(attempt.dispatch_timeout)
            .unwrap_or(started);
        let deadline = attempt
            .hard_deadline
            .map_or(deadline, |hard| deadline.min(time::from_model(hard)));
        tokio::select! {
            biased;
            () = attempt.cancellation.cancelled() => Reauthorization::Cancelled,
            () = time::sleep_until(deadline) => Reauthorization::Deadline,
            refreshed = hook(self.dialect.as_ref()) => match refreshed {
                Ok(()) => Reauthorization::Send(Some(started)),
                Err(_) => Reauthorization::End,
            },
        }
    }

    fn finish(
        &mut self,
        terminal: Self::Terminal,
        deferred: bool,
    ) -> impl Future<Output = Self::Result> + Send {
        ready(finish_attempt(&self.attempt, terminal, deferred))
    }

    fn reset(&mut self) {
        self.attempt.physical = None;
        self.attempt.reset_stream();
    }

    fn cancelled(&mut self) -> Self::Result {
        self.attempt.core.mark_failed();
        Err(self.attempt.cancelled_error())
    }

    fn deadline(&mut self, terminal: Self::Terminal) -> impl Future<Output = Self::Result> + Send {
        ready(if terminal.is_ok() {
            finish_attempt(&self.attempt, terminal, true)
        } else {
            self.attempt.core.mark_failed();
            Err(self.attempt.deadline_error())
        })
    }
}

#[allow(
    clippy::result_large_err,
    reason = "keeps typed dispatch and terminal facts"
)]
fn finish_attempt(
    attempt: &ResponsesAttempt,
    terminal: AttemptResult,
    deferred: bool,
) -> AttemptResult {
    match terminal {
        Ok(response) if deferred => {
            attempt.core.mark_failed();
            Ok(ResponsesAttemptResponse {
                facts: attempt.facts(),
                ..response
            })
        }
        Err(error) => {
            attempt.core.mark_failed();
            Err(error.with_summary(attempt.core.observations_ref().attempt_summary()))
        }
        response => response,
    }
}

fn stream_failure(
    stream: StreamProgress,
    fault: ModelTransportFault,
    detail: String,
) -> RetryFailure {
    RetryFailure::interrupted(fault, detail, stream.delivered, stream.loss)
        .with_phase(Some(ModelRetryPhase::ResponseBody))
}

fn retry_failure(error: &ResponsesAttemptError, stream: StreamProgress) -> Option<RetryFailure> {
    match error {
        ResponsesAttemptError::HttpStatus {
            status,
            class,
            retry_after,
            ..
        } => {
            let refused = refusal_status(*status, *class);
            let detail = if refused == *status {
                format!("HTTP {}", status.as_u16())
            } else {
                format!(
                    "HTTP {} wrapping upstream HTTP {}",
                    status.as_u16(),
                    refused.as_u16()
                )
            };
            RetryFailure::status(
                refused.as_u16(),
                status_outcome(refused) == PhysicalRequestOutcome::DefiniteRejection,
                *retry_after,
                detail,
            )
        }
        ResponsesAttemptError::Transport { source, .. } if !stream.started => {
            RetryFailure::transport(*source, TransportRejection::from_failure(*source))
        }
        _ if !stream.interrupted => None,
        ResponsesAttemptError::Transport { source, .. } => Some(
            stream_failure(stream, transport_fault(*source)?, format!("{source:?}"))
                .with_phase(retry_phase(source.phase())),
        ),
        ResponsesAttemptError::Deadline { .. } => Some(stream_failure(
            stream,
            ModelTransportFault::Timeout,
            "stream idle timeout".to_owned(),
        )),
        ResponsesAttemptError::Stream {
            source:
                source @ (ResponsesFamilyStreamError::Truncated
                | ResponsesFamilyStreamError::MissingTerminal),
            ..
        } => Some(stream_failure(
            stream,
            ModelTransportFault::EndOfStream,
            format!("{source:?}"),
        )),
        _ => None,
    }
}
