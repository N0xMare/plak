//! Repository-only inspection of exact decoded heads without runtime ownership.

use super::{
    AgentSessions, AgentSessionsError, ExactSource, RecoveryRequiredReport, SessionLocator,
    SessionRecoveryPhase,
};
use plakous_agent::internal::CheckpointRecoveryVerdict;
use plakous_agent::internal::facade_support::checkpoint_job_config;

/// What the pure resume predicates permit, before credentialed reconstruction.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfflineReopenOutcome {
    /// No unsettled runtime work.
    OpensQuiescent,
    /// Saved local terminal evidence closes the working turn.
    RecoversSavedTerminal,
    /// Certified abandonment closes the working turn without redispatch.
    RecoversAbandonedTurn,
    /// Runtime open closes an admitted paid workflow without dispatch.
    ResolvesCompactionWorkflow,
    /// Resume restores an effect decision for the operator.
    RestoresEffectDecision,
    /// Resume restores a hosted continuation.
    RestoresHostedContinuation,
    /// Runtime open restores another release-owned working frame.
    RestoresWorkingFrame,
    /// This working phase is outside the build's pure reopen closure.
    RefusesRecoveryScope,
}

/// Content-free checks on one exact head, not reconstructed runtime authority.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OfflineReopenInspection {
    /// The same recovery-scope and closure predicates used by exact open.
    pub outcome: OfflineReopenOutcome,
    /// The recorded recovery phase, absent on a quiescent head.
    pub recovery_phase: Option<SessionRecoveryPhase>,
    /// The recorded process budgets decode without substituting defaults.
    pub job_config_verified: bool,
}

/// Reads one exact session head without writes or dispatch.
/// This does not compile the harness or revalidate credentialed model authority.
///
/// # Errors
/// Returns typed schema, lookup, stale-locator or integrity failures. Refusals
/// from pure recovery checks are returned as content-free fields.
#[doc(hidden)]
pub async fn inspect(
    sessions: &AgentSessions,
    locator: SessionLocator,
) -> Result<(OfflineReopenInspection, Option<RecoveryRequiredReport>), AgentSessionsError> {
    let exact = sessions.load_exact(locator, "inspection").await?;
    Ok((inspect_exact(&exact), exact.recovery_report()))
}

pub(super) fn inspect_exact(exact: &ExactSource) -> OfflineReopenInspection {
    let checkpoint = &exact.checkpoint;
    // One evidence load, one predicate: the same verdict the live open acts on.
    let verdict = plakous_agent::internal::checkpoint_recovery_verdict(checkpoint);
    let recovery_phase = exact.recovery_report().map(|report| report.phase());
    let outcome = match verdict {
        CheckpointRecoveryVerdict::Quiescent => OfflineReopenOutcome::OpensQuiescent,
        CheckpointRecoveryVerdict::Abandon => OfflineReopenOutcome::RecoversAbandonedTurn,
        CheckpointRecoveryVerdict::Finish => OfflineReopenOutcome::RecoversSavedTerminal,
        CheckpointRecoveryVerdict::SettleWorkflow => {
            OfflineReopenOutcome::ResolvesCompactionWorkflow
        }
        CheckpointRecoveryVerdict::Restore(_) => match recovery_phase {
            Some(SessionRecoveryPhase::EffectDecision) => {
                OfflineReopenOutcome::RestoresEffectDecision
            }
            Some(SessionRecoveryPhase::HostedContinuation) => {
                OfflineReopenOutcome::RestoresHostedContinuation
            }
            _ => OfflineReopenOutcome::RestoresWorkingFrame,
        },
        CheckpointRecoveryVerdict::Refuse => OfflineReopenOutcome::RefusesRecoveryScope,
    };
    OfflineReopenInspection {
        outcome,
        recovery_phase,
        job_config_verified: checkpoint_job_config(checkpoint).is_ok(),
    }
}
