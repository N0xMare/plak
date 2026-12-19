//! Driver-owned compaction dispatch, controls and durable publication.

use crate::runtime::PromptCommand;
use crate::runtime::compaction::request::{
    admitted_compaction_runtime, compact_runtime_endpoint_error,
};
use crate::runtime::compaction::{
    CompactOrigin, DurableCompactionIdentity, ExactCompactionRuntime,
};
use crate::runtime::driver::Driver;
use crate::runtime::driver::context::{require_head, stale_head};
use crate::runtime::durable::DurableSessionAddress;
use crate::runtime::observation::{
    compaction_event_reason, compaction_session_event_outcome, compaction_telemetry_tokens,
};
use crate::runtime::operation_record::typed::AttemptFold;
use crate::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason, AgentError,
    AgentErrorKind, AgentSessionEndpointError, CompactionEventOutcome, CompactionMeasurement,
    ContextEvaluationAudit, DriverState, DurableOperationKind, RuntimeLifecycle,
    TelemetryObservationKind,
};
use plakous_model::{
    ContextStatus, ContextStatusKind, ConversationView, Digest, ModelCacheAffinity, ModelError,
    ModelOperationRoot, ModelRequest, PreparedModelCall, TurnId, ValidatedRequestPlan,
};
use std::sync::Arc;

mod dispatch;
mod failure;
mod fences;
mod measure;
mod prepare;
mod publish;
mod settle;

/// The remedy a refusal names when only manual compaction can make room.
pub(in crate::runtime::driver) const MANUAL_COMPACTION_REMEDY: &str =
    "compact the session, or enable scheduled compaction";
const PAID_FOLD_BACKOFF_ROUNDS: usize = 2;
const FAILED_PAID_FOLD_CAP: usize = 3;
/// Committed pressure-forced paid folds one root turn may pay for. Recurring
/// oversized output re-arms pressure after every commit; past this cap a
/// pressure fence uses only the free placeholder rung for the rest of the turn.
const COMMITTED_PRESSURE_FOLD_CAP: usize = 3;

#[derive(Default)]
struct CompactionDetail {
    diagnostic: Option<String>,
    no_eligible_detail: Option<&'static str>,
    exhausted: bool,
    rung: Option<&'static str>,
    /// Idle gap before the paid call, when one dispatched.
    idle_gap: Option<std::time::Duration>,
}

/// The fixed inputs of one compaction attempt, shared by its phases.
struct CompactionAttempt<'a> {
    active: Option<&'a PromptCommand>,
    request: &'a AgentCompactSessionRequest,
    origin: CompactOrigin,
    identity: DurableCompactionIdentity,
}

/// The head one pass of the compaction ladder measured as its source.
struct MeasuredSource {
    checkpoint: Arc<DriverState>,
    cache_affinity: ModelCacheAffinity,
    projection: ConversationView,
    harness_plan: Digest,
    before: ContextEvaluationAudit,
    occupancy_before: Option<u64>,
    fits: bool,
    native: bool,
    scheduled_pending_qualified: bool,
}

/// The selected request with its sole prepared dispatch capability.
struct PreparedCompaction {
    request: ModelRequest,
    cut_identity: Digest,
    validated: ValidatedRequestPlan,
    prepared: PreparedModelCall,
}

/// How one compaction phase ended.
enum CompactionPhase {
    Next(Box<PreparedCompaction>),
    Done(AgentCompactSessionOutcome),
}

enum TurnCompactionOutcome {
    Committed,
    Deferred,
    Exhausted {
        outcome: CompactionEventOutcome,
        refusal: Option<crate::CompactionRefusalReason>,
    },
}

impl TurnCompactionOutcome {
    fn committed(&self) -> bool {
        matches!(self, Self::Committed)
    }
}

/// A finalized compaction provider record that failed after dispatch, so it
/// was billed and did not commit.
fn failed_paid_fold(record: &crate::runtime::LedgerOperation) -> bool {
    record.fold() == Some(AttemptFold::CompactionFailed) && possibly_billed(record)
}

/// A root's paid folds since its command: failed paid folds, the failures
/// since the last applied fold, and its model rounds since the last applied
/// or failed fold. A fold that neither applied nor failed changes none.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct PaidFoldHistory {
    pub(crate) failures: usize,
    pub(crate) consecutive_failures: usize,
    pub(crate) rounds: usize,
}

/// `turn_id`'s [`PaidFoldHistory`]; `None` when the ledger no longer holds
/// its command.
pub(crate) fn paid_fold_history(
    ledger: &crate::RuntimeOperationLedger,
    turn_id: TurnId,
) -> Option<PaidFoldHistory> {
    // The ledger retains every operation since this root's command. Read
    // paid finalization fences, not placeholder commits or provider success:
    // a completed summary can still fail the shrink proof and be billed.
    let operations = ledger.operations();
    let start = operations.iter().position(|record| {
        matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(root) } if *root == turn_id)
    })?;
    let mut history = PaidFoldHistory {
        failures: 0,
        consecutive_failures: 0,
        rounds: 0,
    };
    for record in &operations[start..] {
        if !record.is_folded() {
            continue;
        }
        match record.kind() {
            DurableOperationKind::Provider {
                root: ModelOperationRoot::SessionWorkflow(_),
                ..
            } => {
                if record.fold() == Some(AttemptFold::CompactionApplied) {
                    history.consecutive_failures = 0;
                    history.rounds = 0;
                } else if failed_paid_fold(record) {
                    history.failures += 1;
                    history.consecutive_failures += 1;
                    history.rounds = 0;
                }
            }
            DurableOperationKind::Provider {
                root: ModelOperationRoot::Turn(root),
                ..
            } if *root == turn_id => history.rounds += 1,
            _ => {}
        }
    }
    Some(history)
}

fn possibly_billed(record: &crate::runtime::LedgerOperation) -> bool {
    !record.dispatches().is_empty() && !record.proven_not_dispatched()
}

/// Whether `checkpoint`'s newest finalized provider call is a fold that failed
/// after dispatch. The same source would fail the same way, so neither a turn
/// fence nor the host pays for another fold before a model round runs or a fold
/// commits. A placeholder successor makes no provider call and leaves it set; a
/// fold a lost process abandoned does not set it.
pub(crate) fn paid_fold_failed_since_last_round(checkpoint: &DriverState) -> bool {
    ledger_paid_fold_failed_since_last_round(checkpoint.ledger())
}

/// [`paid_fold_failed_since_last_round`] over a ledger. Quiescent retention
/// keeps the newest finalized provider record, so retention never changes it.
pub(crate) fn ledger_paid_fold_failed_since_last_round(
    ledger: &crate::RuntimeOperationLedger,
) -> bool {
    let operations = ledger.operations();
    for record in operations.iter().rev() {
        if !record.is_folded() {
            continue;
        }
        match record.kind() {
            DurableOperationKind::Provider {
                root: ModelOperationRoot::SessionWorkflow(_),
                ..
            } => return failed_paid_fold(record),
            DurableOperationKind::Provider { .. } => return false,
            _ => {}
        }
    }
    false
}

fn has_zero_headroom(status: &ContextStatus) -> bool {
    use plakous_model::ContextHeadroom;
    match status.kind() {
        ContextStatusKind::WouldOverflow(_) | ContextStatusKind::ProtectedOverflow(_) => true,
        ContextStatusKind::Fits {
            headroom:
                ContextHeadroom::Shared(tokens)
                | ContextHeadroom::ProviderReservedInput { input: tokens }
                | ContextHeadroom::Separate { input: tokens, .. }
                | ContextHeadroom::SharedWithOutputCap { shared: tokens, .. },
        } => tokens.value() == 0,
        _ => false,
    }
}

impl Driver {
    pub(super) async fn compact_session(
        &mut self,
        active: Option<&PromptCommand>,
        request: AgentCompactSessionRequest,
        origin: CompactOrigin,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        self.compact_session_with_detail(
            active,
            request,
            origin,
            &mut CompactionDetail::default(),
            None,
        )
        .await
    }

    async fn compact_session_with_detail(
        &mut self,
        active: Option<&PromptCommand>,
        request: AgentCompactSessionRequest,
        origin: CompactOrigin,
        committed_detail: &mut CompactionDetail,
        measurement: Option<CompactionMeasurement>,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        if self.compaction_in_flight {
            return Err(AgentSessionEndpointError::Busy);
        }
        let checkpoint = self.authority.checkpoint();
        require_head(
            &checkpoint.topology(),
            request.session_id,
            request.branch_id,
            request.checkpoint_id,
        )?;
        let working_empty = checkpoint.canonical().working().segments().is_empty();
        let busy = match origin {
            CompactOrigin::Endpoint => {
                active.is_some() || !matches!(checkpoint.lifecycle(), RuntimeLifecycle::Quiescent)
            }
            CompactOrigin::TurnFence { .. } => {
                active.is_none()
                    || !matches!(checkpoint.lifecycle(), RuntimeLifecycle::Working { .. })
                    || !working_empty
            }
        };
        if busy {
            return Err(AgentSessionEndpointError::Busy);
        }
        self.compaction_in_flight = true;
        let outcome = Box::pin(self.compact_session_admitted(
            active,
            request,
            origin,
            committed_detail,
            measurement,
        ))
        .await;
        self.compaction_in_flight = false;
        outcome
    }

    async fn compact_session_admitted(
        &mut self,
        active: Option<&PromptCommand>,
        mut request: AgentCompactSessionRequest,
        origin: CompactOrigin,
        committed_detail: &mut CompactionDetail,
        measurement: Option<CompactionMeasurement>,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let checkpoint = self.authority.checkpoint();
        let source = DurableSessionAddress::new(
            request.session_id,
            request.branch_id,
            request.checkpoint_id,
        );
        let identity = DurableCompactionIdentity::new(&request.operation_id, source)
            .map_err(|_| AgentSessionEndpointError::InvalidInput)?;
        let runtime = match (origin, request.runtime.take()) {
            (CompactOrigin::TurnFence { .. } | CompactOrigin::Endpoint, None)
                if origin.is_turn_fence() =>
            {
                ExactCompactionRuntime {
                    model: Arc::clone(&self.model),
                    provider_configuration: Arc::clone(&self.provider_configuration),
                    clock: Arc::clone(&self.clock),
                    model_operation_timeout: self.config.model_operation_timeout,
                }
            }
            (CompactOrigin::Endpoint, Some(builder)) => {
                let (authority, checked_at) = self
                    .request_authority(Arc::clone(&builder.model), builder.clock.now())
                    .await
                    .map_err(|error| compact_runtime_endpoint_error(&error))?;
                crate::runtime::admission::validate_configuration_runtime_authority(
                    &builder.provider_configuration,
                    builder.provider_configuration.effective().descriptor(),
                    &authority,
                    checked_at,
                )
                .map_err(|error| {
                    compact_runtime_endpoint_error(&AgentError::new(
                        AgentErrorKind::InvalidInput,
                        error.to_string(),
                    ))
                })?;
                let current = self.authority.checkpoint();
                if current.id() != checkpoint.id() {
                    return Err(stale_head(&current.topology()));
                }
                if self.active_root.is_some()
                    || !matches!(current.lifecycle(), RuntimeLifecycle::Quiescent)
                {
                    return Err(AgentSessionEndpointError::Busy);
                }
                admitted_compaction_runtime(builder, &current)
                    .map_err(|error| compact_runtime_endpoint_error(&error))?
            }
            _ => return Err(AgentSessionEndpointError::InvalidInput),
        };
        let compaction_reason = compaction_event_reason(request.reason);
        let compaction_turn_id = active.map(|command| command.turn_id);
        let compaction_context = self.telemetry_context_for_turn(compaction_turn_id);
        self.emit_telemetry(
            compaction_context,
            &TelemetryObservationKind::CompactionStarted {
                reason: compaction_reason,
            },
        );
        let compaction_started = crate::executor::now();
        let mut measured_source_tokens = None;
        let outcome = Box::pin(self.compact_session_after_runtime(
            active,
            request,
            origin,
            identity,
            runtime,
            &mut measured_source_tokens,
            committed_detail,
        ))
        .await;
        let compaction_elapsed = compaction_started.elapsed();
        let (tokens_before, tokens_after, compaction_usage) =
            compaction_telemetry_tokens(&self.authority, &outcome);
        let measurement = CompactionMeasurement {
            idle_gap: committed_detail.idle_gap,
            ..measurement.unwrap_or_else(|| self.compaction_measurement(None))
        };
        self.emit_telemetry(
            compaction_context,
            &TelemetryObservationKind::CompactionFinished {
                refusal: outcome.as_ref().err().map(compaction_refusal_reason),
                elapsed: compaction_elapsed,
                outcome: compaction_session_event_outcome(&outcome),
                reason: compaction_reason,
                tokens_before: tokens_before.or(measured_source_tokens),
                tokens_after,
                usage: compaction_usage,
                measurement,
            },
        );
        if let Some(command) = active {
            command
                .shared
                .record_compaction_telemetry(compaction_elapsed);
        }
        outcome
    }

    async fn compact_session_after_runtime(
        &mut self,
        active: Option<&PromptCommand>,
        request: AgentCompactSessionRequest,
        origin: CompactOrigin,
        identity: DurableCompactionIdentity,
        runtime: ExactCompactionRuntime,
        measured_source_tokens: &mut Option<u64>,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let _model_root_scope = Arc::clone(&runtime.model)
            .begin_operation_root(ModelOperationRoot::SessionWorkflow(identity.workflow_id))
            .map_err(ModelError::from)
            .map_err(|error| self.compact_preparation_endpoint_error(error))?;
        let attempt = CompactionAttempt {
            active,
            request: &request,
            origin,
            identity,
        };
        // Stage 1: automatic compaction at the occupancy trigger first masks
        // cold tool outputs offline and stops when that is enough. Manual
        // compaction is an explicit ask for a summary.
        if request.reason == AgentCompactionReason::Scheduled
            && origin.masks_observations_first()
            && let Some(outcome) =
                Box::pin(self.mask_cold_observations(active, origin, &runtime, identity, &request))
                    .await?
        {
            committed_detail.rung = Some("observation masking");
            return Ok(outcome);
        }
        // A native successor keeps every newest user message its token budget
        // admits, so only the sealed harness cut bounds the segment count.
        let native_allowed = !origin.segment_pressure_only();
        let measured = self
            .measure_compaction_source(
                &attempt,
                &runtime,
                native_allowed,
                measured_source_tokens,
                committed_detail,
            )
            .await?;
        if origin.is_turn_fence() && !self.paid_fold_admissible(origin.pressure_forced()) {
            return self
                .compaction_source_placeholders(&attempt, &runtime, &measured, committed_detail)
                .await;
        }
        let prepared = match self
            .select_compaction_request(&attempt, &runtime, &measured, committed_detail)
            .await?
        {
            CompactionPhase::Next(prepared) => *prepared,
            CompactionPhase::Done(outcome) => return Ok(outcome),
        };
        Box::pin(self.dispatch_compaction(&attempt, runtime, &measured, prepared, committed_detail))
            .await
    }
}

/// A redacted operator reason for an endpoint refusal.
///
/// The typed error carries checkpoint identities on its stale variant; those
/// are useless to an operator and are not put in a session log, so each
/// variant maps to a fixed phrase instead of a `Display` impl.
fn compaction_endpoint_refusal(error: &AgentSessionEndpointError) -> &str {
    match error {
        AgentSessionEndpointError::Backpressure => "the actor ingress was full",
        AgentSessionEndpointError::Busy => "the branch had admitted work in flight",
        AgentSessionEndpointError::Stale { .. } => "the source no longer named this checkpoint",
        AgentSessionEndpointError::Unavailable => {
            "model preparation produced no inspectable status"
        }
        AgentSessionEndpointError::OutcomeUnknown => "the compaction outcome is unknown",
        AgentSessionEndpointError::InvalidInput => "the request failed canonical validation",
        AgentSessionEndpointError::Rejected { reason } => reason,
    }
}

fn compaction_refusal_reason(error: &AgentSessionEndpointError) -> crate::CompactionRefusalReason {
    use crate::CompactionRefusalReason as Reason;
    match error {
        AgentSessionEndpointError::Backpressure => Reason::Backpressure,
        AgentSessionEndpointError::Busy => Reason::Busy,
        AgentSessionEndpointError::Stale { .. } => Reason::Stale,
        AgentSessionEndpointError::Unavailable | AgentSessionEndpointError::OutcomeUnknown => {
            Reason::Unavailable
        }
        AgentSessionEndpointError::InvalidInput => Reason::InvalidInput,
        AgentSessionEndpointError::Rejected { .. } => Reason::Rejected,
    }
}
