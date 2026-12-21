//! The one recovery predicate (spec 01 §5.5): a pure decision over the exact
//! head checkpoint. The live open, the read-only `SQLite` inspection and the
//! rehearsal differ only in where they load the evidence from.

use super::{DecisionBarrier, RootClosure, newest_root_turn_closure, root_turn_command};
use crate::runtime::continuation::decode_restored_continuation;
use crate::runtime::durable::workflow_closure::{WorkflowClosure, workflow_compaction_closure};
use crate::session::rows::RootRow;
use crate::{AgentError, AgentErrorKind, DriverState, RuntimeLifecycle};
use plakous_model::ModelOperationRoot;

/// What a newly opened owner does with a head, and what every read-only caller
/// predicts it does.
pub(in crate::runtime) enum RecoveryVerdict {
    Quiescent,
    /// A restorable effect decision.
    Restore,
    /// The closure-table row this head matches, published by the open.
    Close(Box<RootClosure>),
    /// The session-workflow compaction row this head matches, published by
    /// the open with the workflow's `WorkflowSettled` fact.
    SettleWorkflow(Box<WorkflowClosure>),
    /// Typed integrity: a live driver of this build never writes this head.
    Refuse(AgentError),
}

impl RecoveryVerdict {
    pub(in crate::runtime) const fn closes(&self) -> bool {
        matches!(self, Self::Close(_) | Self::SettleWorkflow(_))
    }

    pub(in crate::runtime) const fn refuses(&self) -> bool {
        matches!(self, Self::Refuse(_))
    }

    pub(in crate::runtime) fn into_closure(self) -> Result<Option<RootClosure>, AgentError> {
        match self {
            Self::Close(closure) => Ok(Some(*closure)),
            Self::Refuse(refusal) => Err(refusal),
            Self::Quiescent | Self::Restore | Self::SettleWorkflow(_) => Ok(None),
        }
    }
}

/// The ledger and lifecycle are the validated projection of the open rows.
/// Only an admitted root may close, and it must close its own command.
pub(in crate::runtime) fn recovery_verdict(
    open: Option<&RootRow>,
    head: &DriverState,
    barrier: DecisionBarrier,
) -> RecoveryVerdict {
    let mismatch = || {
        RecoveryVerdict::Refuse(AgentError::new(
            AgentErrorKind::Session,
            "the open root and working state disagree",
        ))
    };
    let (open, root) = match (open, head.lifecycle()) {
        (None, RuntimeLifecycle::Quiescent) => return RecoveryVerdict::Quiescent,
        (Some(open), RuntimeLifecycle::Working { root, .. }) => (open, root.operation_root()),
        _ => return mismatch(),
    };
    if let ModelOperationRoot::Turn(turn_id) = open.root {
        if !root_turn_command(head.ledger(), turn_id)
            .is_ok_and(|command| command.command_id() == open.command.as_str())
        {
            return mismatch();
        }
    } else if open.root != root {
        return mismatch();
    }
    match workflow_compaction_closure(head) {
        Ok(Some(_)) if open.root != root => return mismatch(),
        Ok(Some(closure)) => return RecoveryVerdict::SettleWorkflow(Box::new(closure)),
        Ok(None) => {}
        Err(error) => return RecoveryVerdict::Refuse(error),
    }
    let mut barrier = barrier;
    if barrier == DecisionBarrier::Restore
        && let Ok(frame) = decode_restored_continuation(head)
    {
        use crate::runtime::DurableActorCommandEffect as Effect;
        let reference = crate::runtime::control::decision_prefix(&frame.decision);
        let ledger = head.ledger();
        if ledger.iter_commands().any(|receipt| {
            receipt.turn_id() == Some(frame.root.turn_id)
                && receipt.disposition() == crate::DurableCommandDisposition::Accepted
                && match receipt.effect() {
                    Effect::CancelRequested | Effect::CancelAlreadyRequested => true,
                    Effect::EffectDecisionAllowed | Effect::EffectDecisionDenied => {
                        receipt.input().starts_with(&reference)
                    }
                    Effect::SteerQueued { .. } => {
                        ledger.command_operation(receipt).is_some_and(|op| {
                            !op.is_folded()
                                && !frame
                                    .steering
                                    .iter()
                                    .any(|saved| saved.operation_id.0 == op.operation_id())
                        })
                    }
                    _ => false,
                }
        }) {
            barrier = DecisionBarrier::Close(crate::AbandonmentCause::Interrupted);
        }
    }
    let refusal = match newest_root_turn_closure(head, barrier) {
        Ok(Some(closure)) => {
            // A fenced in-turn compaction may be the only outstanding work
            // after the root already delivered RecoveryRequired.
            if matches!(open.root, ModelOperationRoot::Turn(_))
                && closure.command_id() != &open.command
            {
                return mismatch();
            }
            return RecoveryVerdict::Close(Box::new(closure));
        }
        Ok(None) => {
            return RecoveryVerdict::Refuse(AgentError::new(
                AgentErrorKind::Internal,
                "a working head has no closure",
            ));
        }
        Err(error) if error.kind() == AgentErrorKind::OutcomeUnknown => error,
        Err(error) => return RecoveryVerdict::Refuse(error),
    };
    // Only an effect decision's continuation decodes here.
    if barrier == DecisionBarrier::Restore
        && root == open.root
        && decode_restored_continuation(head).is_ok()
    {
        return RecoveryVerdict::Restore;
    }
    RecoveryVerdict::Refuse(refusal)
}

/// The one recovery predicate's verdict over an exact head (spec 01 §5.5),
/// for read-only callers that load the same evidence an open does.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointRecoveryVerdict {
    Quiescent,
    /// A restorable effect decision; not a closure.
    Restore,
    /// A closure that finishes the turn from its recorded terminal.
    Finish,
    /// A closure that abandons the turn's unfinished work.
    Abandon,
    /// A closure that settles an admitted session-workflow compaction.
    SettleWorkflow,
    /// Typed integrity: no row admits this head.
    Refuse,
}

/// Classifies the head through the one recovery predicate.
#[doc(hidden)]
#[must_use]
pub fn checkpoint_recovery_verdict(checkpoint: &DriverState) -> CheckpointRecoveryVerdict {
    match recovery_verdict(checkpoint.open_root(), checkpoint, DecisionBarrier::Restore) {
        RecoveryVerdict::Quiescent => CheckpointRecoveryVerdict::Quiescent,
        RecoveryVerdict::Restore => CheckpointRecoveryVerdict::Restore,
        RecoveryVerdict::Close(closure) => match *closure {
            RootClosure::Abandon { .. } => CheckpointRecoveryVerdict::Abandon,
            RootClosure::FinalizeRecorded { .. } | RootClosure::Complete(_) => {
                CheckpointRecoveryVerdict::Finish
            }
        },
        RecoveryVerdict::SettleWorkflow(_) => CheckpointRecoveryVerdict::SettleWorkflow,
        RecoveryVerdict::Refuse(_) => CheckpointRecoveryVerdict::Refuse,
    }
}
