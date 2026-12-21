//! Same-turn controls are not provider or tool work.

use super::{
    AgentError, DurableCommandDisposition, DurableOperationKind, RuntimeOperationLedger,
    SessionStoreError, TurnId, runtime_manifest_error,
};
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::{CommandPhase, CommandReport, NotApplied, Phase};
use crate::runtime::{DurableActorCommandEffect, LedgerOperation};

pub(super) fn same_turn_control(
    ledger: &RuntimeOperationLedger,
    record: &LedgerOperation,
    turn_id: TurnId,
) -> bool {
    matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) } if *bound == turn_id)
        && ledger.operation_command(record).is_some_and(|command| {
            command.turn_id() == Some(turn_id)
                && command.disposition() == DurableCommandDisposition::Accepted
                && matches!(
                    command.effect(),
                    DurableActorCommandEffect::SteerQueued { position: 1.. }
                        | DurableActorCommandEffect::CancelRequested
                        | DurableActorCommandEffect::CancelAlreadyRequested
                        | DurableActorCommandEffect::CancelAlreadyTerminal
                        | DurableActorCommandEffect::EffectDecisionAllowed
                        | DurableActorCommandEffect::EffectDecisionDenied
                )
        })
}

pub(in crate::runtime) fn has_unapplied_steering(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> bool {
    ledger.iter_commands().any(|command| {
        command.turn_id() == Some(turn_id)
            && command.disposition() == DurableCommandDisposition::Accepted
            && matches!(
                command.effect(),
                DurableActorCommandEffect::SteerQueued { position: 1.. }
            )
            && ledger
                .command_operation(command)
                .and_then(|record| record.operation().as_command())
                .and_then(crate::runtime::operation_record::typed::CommandOp::report)
                .is_some_and(steering_not_applied)
    })
}

/// Whether a steer operation's report says the turn ended before the steer
/// applied: a recovering closure's, or the live terminal's closure of a
/// pending command.
pub(in crate::runtime) const fn steering_not_applied(report: &CommandReport) -> bool {
    matches!(
        report,
        CommandReport::NotApplied(NotApplied::SteerUnapplied | NotApplied::ClosedByTerminal)
    )
}

pub(super) fn settle_control(
    ledger: &RuntimeOperationLedger,
    record: &LedgerOperation,
) -> Result<RuntimeOperationLedger, AgentError> {
    let steering = matches!(
        ledger
            .operation_command(record)
            .map(crate::DurableCommandRecord::effect),
        Some(DurableActorCommandEffect::SteerQueued { .. })
    );
    let report = CommandReport::NotApplied(if steering {
        NotApplied::SteerUnapplied
    } else {
        NotApplied::TurnEnded
    });
    let settled = |not_dispatched| {
        vec![
            CommandPhase::Settled {
                not_dispatched,
                report: report.clone(),
            },
            CommandPhase::Closed(report.clone()),
        ]
    };
    let phases = match record.class() {
        OperationClass::Prepared => settled(true),
        OperationClass::Dispatched => settled(false),
        OperationClass::Settled => {
            let prior = record
                .operation()
                .as_command()
                .and_then(crate::runtime::operation_record::typed::CommandOp::report)
                .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
            // Live promotion appends the Steering segment and finalizes the
            // operation atomically, so an unfinalized completed steer is
            // unapplied. A proof of non-dispatch keeps its own report.
            let completed = !record.proven_not_dispatched();
            vec![CommandPhase::Closed(if steering && completed {
                report
            } else {
                prior.clone()
            })]
        }
        OperationClass::Folded => return Ok(ledger.clone()),
        _ => return Err(AgentError::from_store(SessionStoreError::corrupt())),
    };
    ledger
        .advance(
            record.operation_id(),
            phases.into_iter().map(Phase::Command),
        )
        .map_err(runtime_manifest_error)
}

#[cfg(test)]
pub(super) mod tests;
