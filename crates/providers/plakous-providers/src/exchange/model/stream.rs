//! Drive canonical events and report the terminal carrying the attempt facts.
use crate::exchange::family::{
    FamilyAttemptError, FamilyAttemptEventReceiver, FamilyAttemptProtocolError, FamilyWire,
};
use futures_util::{Stream, StreamExt};
use plakous_model::{
    ModelDiagnostic, ModelError, ModelEvent, PreparedCallRecord, ResolvedModelDescriptor,
};
use std::{collections::VecDeque, task::Poll};

#[derive(Clone, Copy)]
pub(crate) struct Errors<W: FamilyWire> {
    pub(crate) attempt: fn(&ResolvedModelDescriptor, &FamilyAttemptError<W>) -> ModelError,
    pub(crate) observation:
        fn(&ResolvedModelDescriptor, &FamilyAttemptProtocolError<W>) -> ModelError,
}

pub(crate) struct Execution {
    pub(crate) client: crate::exchange::family::Client,
    pub(crate) origin: crate::transport::Origin,
    pub(crate) clock: std::sync::Arc<dyn plakous_model::Clock>,
    pub(crate) timeout: std::time::Duration,
    pub(crate) error_bytes: usize,
    pub(crate) event_capacity: usize,
    pub(crate) turn_rooted: bool,
}

pub(crate) fn prepare_model_call<W, H>(
    errors: Errors<W>,
    record: PreparedCallRecord,
    descriptor: ResolvedModelDescriptor,
    execution: Execution,
    operation: crate::exchange::family::PreparedFamilyHttpOperation<W>,
    hooks: H,
    redispatch: Option<crate::exchange::family::FamilyRedispatchFn<W, H>>,
    diagnostics: VecDeque<ModelDiagnostic>,
) -> plakous_model::PreparedModelCall
where
    W: FamilyWire + Unpin,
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
            Ok(Box::pin(joined_stream(
                errors,
                descriptor,
                diagnostics,
                operation,
                receiver,
            )) as plakous_model::ModelStream)
        })
    })
}
pub(crate) fn joined_stream<W: FamilyWire>(
    errors: Errors<W>,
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
            Err(error) => Some((errors.attempt)(&descriptor, error)),
            Ok(()) => observation_error
                .as_ref()
                .map(|error| (errors.observation)(&descriptor, error)),
        };
        Poll::Ready(error.map(Err))
    })
}
