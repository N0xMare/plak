//! Bounded store calls and exact commit acknowledgement recovery.

use super::storage_pause::StoragePause;
use crate::internal::rows::{Commit, Committed};
use crate::{
    AgentError, AgentErrorKind, DurabilityAttemptKind, DurabilityAttemptOutcome, RowStore,
    SessionStoreError, TelemetryContext, TelemetryEmitter, TelemetryObservation,
    TelemetryObservationKind, TelemetryTerminalStatus,
};
use plakous_model::Clock;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
#[derive(Clone, Copy)]
pub(in crate::runtime) enum StorePhase {
    Create,
    Fork,
    LoadBranch,
    ReadFeed,
    Commit,
    RecoverStorage,
    Release,
    Prune,
    Flush,
    Shutdown,
}

impl StorePhase {
    const fn timeout_message(self) -> &'static str {
        match self {
            Self::Create => "session store create phase exceeded its configured deadline",
            Self::Fork => "session store fork phase exceeded its configured deadline",
            Self::LoadBranch => "session store branch-load phase exceeded its configured deadline",
            Self::ReadFeed => "session store feed-read phase exceeded its configured deadline",
            Self::Commit => "session store commit phase exceeded its configured deadline",
            Self::RecoverStorage => {
                "session store storage recovery phase exceeded its configured deadline"
            }
            Self::Release => "session store release phase exceeded its configured deadline",
            Self::Prune => "session store prune phase exceeded its configured deadline",
            Self::Flush => "session store flush phase exceeded its configured deadline",
            Self::Shutdown => "session store shutdown phase exceeded its configured deadline",
        }
    }
}

pub(in crate::runtime) enum StoreCallError {
    Store(SessionStoreError),
    Timeout(StorePhase),
}

impl StoreCallError {
    pub(in crate::runtime) fn is(&self, expected: SessionStoreError) -> bool {
        matches!(self, Self::Store(error) if *error == expected)
    }

    pub(in crate::runtime) fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_)
                | Self::Store(
                    SessionStoreError::BackendUnavailable | SessionStoreError::BackendBusy
                )
        )
    }

    pub(in crate::runtime) fn into_agent(self) -> AgentError {
        match self {
            Self::Store(error) => AgentError::from_store(error),
            Self::Timeout(phase) => AgentError::from_canonical_parts(
                AgentErrorKind::Session,
                phase.timeout_message(),
                None,
                None,
                Some(SessionStoreError::BackendBusy),
            ),
        }
    }

    pub(in crate::runtime) fn into_ambiguous_agent(self) -> AgentError {
        match self {
            Self::Store(error) => AgentError::from_ambiguous_store(error),
            Self::Timeout(phase) => AgentError::from_canonical_parts(
                AgentErrorKind::OutcomeUnknown,
                phase.timeout_message(),
                None,
                None,
                Some(SessionStoreError::BackendBusy),
            ),
        }
    }
}

pub(in crate::runtime) async fn store_call<T>(
    phase: StorePhase,
    timeout: Duration,
    future: impl Future<Output = Result<T, SessionStoreError>>,
) -> Result<T, StoreCallError> {
    crate::executor::timeout(timeout, future)
        .await
        .map_err(|_| StoreCallError::Timeout(phase))?
        .map_err(StoreCallError::Store)
}

/// A passive SQLite checkpoint can contend with a reader while
/// releasing together. Release and flush are idempotent; retry only a
/// definite busy refusal under the original bound, never an ambiguous failure.
pub(in crate::runtime) async fn cleanup_store_call<T, F>(
    phase: StorePhase,
    timeout: Duration,
    mut operation: impl FnMut() -> F,
    externally_cancelled: impl Fn() -> bool + Sync,
) -> Result<T, StoreCallError>
where
    F: Future<Output = Result<T, SessionStoreError>>,
{
    let start = crate::executor::now();
    let mut remaining = timeout;
    if remaining.is_zero() {
        return Err(StoreCallError::Timeout(phase));
    }
    loop {
        let result =
            capacity_store_call(phase, remaining, &mut operation, &externally_cancelled).await;
        if !matches!(
            result,
            Err(StoreCallError::Store(SessionStoreError::BackendBusy))
        ) {
            return result;
        }
        remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return result;
        }
        crate::executor::sleep(remaining.min(Duration::from_millis(10))).await;
        remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return result;
        }
    }
}

/// Retries only a proven capacity refusal, retaining the caller's exact
/// mutation. An ambiguous acknowledgement is returned for reconciliation,
/// never repeated. Each physical call is bounded; the retained mutation waits
/// until it is writable or its owner/host interrupts the outage.
pub(in crate::runtime) async fn capacity_store_call<T, F>(
    phase: StorePhase,
    timeout: Duration,
    mut operation: impl FnMut() -> F,
    externally_cancelled: impl Fn() -> bool + Sync,
) -> Result<T, StoreCallError>
where
    F: Future<Output = Result<T, SessionStoreError>>,
{
    let pause = StoragePause::current();
    let mut waiting = None;
    loop {
        let result = crate::executor::timeout(timeout, operation())
            .await
            .map_err(|_| StoreCallError::Timeout(phase))?
            .map_err(StoreCallError::Store);
        if !matches!(
            result,
            Err(StoreCallError::Store(SessionStoreError::StorageFull))
        ) {
            return result;
        }
        waiting.get_or_insert_with(|| pause.enter());
        if !pause.retry(&externally_cancelled).await {
            return result;
        }
    }
}

pub(in crate::runtime) struct DurabilityCommitTelemetry {
    pub(in crate::runtime) emitter: Arc<TelemetryEmitter>,
    pub(in crate::runtime) clock: Arc<dyn Clock>,
    pub(in crate::runtime) context: TelemetryContext,
}

impl DurabilityCommitTelemetry {
    pub(in crate::runtime) fn emit_cleanup<T>(
        &self,
        elapsed: Duration,
        phase: DurabilityAttemptKind,
        result: &Result<T, AgentError>,
    ) {
        self.emit_attempt(
            elapsed,
            phase,
            if result.is_ok() {
                DurabilityAttemptOutcome::Joined
            } else {
                DurabilityAttemptOutcome::Failed
            },
        );
    }

    fn emit(&self, kind: &TelemetryObservationKind) {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.emitter.emit(TelemetryObservation::new(
                self.context,
                self.clock.now(),
                *kind,
            ));
        }));
    }

    fn emit_attempt(
        &self,
        elapsed: Duration,
        attempt: DurabilityAttemptKind,
        outcome: DurabilityAttemptOutcome,
    ) {
        self.emit(&TelemetryObservationKind::DurabilityAttemptFinished {
            elapsed,
            attempt,
            outcome,
        });
    }

    fn emit_finished(&self, elapsed: Duration, status: TelemetryTerminalStatus) {
        self.emit(&TelemetryObservationKind::DurabilityFinished { elapsed, status });
    }
}

/// Retry the identical CAS and id once after an ambiguous acknowledgement.
/// The store checks the feed id before checking the (now possibly stale) head.
pub(super) async fn commit_rows(
    store: &dyn RowStore,
    timeout: Duration,
    request: Commit,
    telemetry: Option<&DurabilityCommitTelemetry>,
) -> Result<Committed, AgentError> {
    let started = crate::executor::now();
    let write = || {
        capacity_store_call(
            StorePhase::Commit,
            timeout,
            || store.commit(request.clone()),
            || store.storage_wait_cancelled(),
        )
    };
    let first = write().await;
    if let Some(t) = telemetry {
        t.emit_attempt(
            started.elapsed(),
            DurabilityAttemptKind::InitialCommit,
            if first.is_ok() {
                DurabilityAttemptOutcome::Committed
            } else {
                DurabilityAttemptOutcome::Failed
            },
        );
    }
    let result = match first {
        Err(error) if error.is_retryable() => {
            let retry = crate::executor::now();
            let result = write().await;
            if let Some(t) = telemetry {
                t.emit_attempt(
                    retry.elapsed(),
                    DurabilityAttemptKind::InitialAcknowledgementRecovery,
                    if result.is_ok() {
                        DurabilityAttemptOutcome::RecoveredAcknowledgement
                    } else {
                        DurabilityAttemptOutcome::Failed
                    },
                );
            }
            result.map_err(StoreCallError::into_ambiguous_agent)
        }
        other => other.map_err(StoreCallError::into_agent),
    }
    .and_then(|receipt| {
        if receipt.session != request.session
            || receipt.head.checkpoint != request.id
            || Some(receipt.head.revision) != request.expected.revision.checked_next()
        {
            return Err(AgentError::from_ambiguous_store(
                SessionStoreError::corrupt(),
            ));
        }
        Ok(receipt)
    });
    if let Some(t) = telemetry {
        t.emit_finished(
            started.elapsed(),
            if result.is_ok() {
                TelemetryTerminalStatus::Completed
            } else {
                TelemetryTerminalStatus::Failed
            },
        );
    }
    result
}
