use super::*;
use crate::RuntimeComponentKind;
use crate::runtime::compaction::record::compaction_checkpoint_id;
use crate::runtime::continuation::runtime_component;
use crate::session::rows::{AttemptOutcome, AttemptPhase, CallOutcome, CallPhase};
use plakous_model::{
    AttemptId, CallId, Digest, DigestDomain, FinishDetails, FinishReason, ModelResponse, TurnId,
    Usage,
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn operator_resolution_of_an_unknown_call_is_the_only_retained_settlement() -> TestResult {
    let turn_id = TurnId::try_from(Uuid::from_u128(1))?;
    let root = RootId::Turn(turn_id);
    let checkpoint = |n| CheckpointId::try_from(Uuid::from_u128(n));
    let unknown = Record::new(
        1,
        Kind::Effect {
            turn_id,
            attempt_id: AttemptId::try_from(Uuid::from_u128(2))?,
            call_id: CallId::try_from(Uuid::from_u128(3))?,
            source_index: 0,
        },
        runtime_component(RuntimeComponentKind::Operation, b"request".to_vec())?,
        vec![
            Transition::new(checkpoint(1)?, State::Prepared),
            Transition::new(checkpoint(2)?, State::Dispatched),
            Transition::new(
                checkpoint(3)?,
                State::OutcomeUnknown(runtime_component(
                    RuntimeComponentKind::Operation,
                    b"unknown".to_vec(),
                )?),
            ),
        ],
    )?;
    let mut rows = vec![];
    calls::append(&mut rows, root, &unknown, 0)?;
    let [
        RowDelta::Call(prepared),
        RowDelta::Call(dispatched),
        RowDelta::Command(pending),
    ] = rows.as_slice()
    else {
        return Err("uncertainty must not consume the settlement".into());
    };
    let mut phases = vec![prepared.clone(), dispatched.clone()];
    let before = RuntimeOperationLedger::call_from_rows(&phases)?;
    assert_eq!(
        restore_progress(before, Some(decode(&pending.record)?))?,
        unknown
    );
    let evidence = runtime_component(
        RuntimeComponentKind::Operation,
        b"operator evidence".to_vec(),
    )?;
    let resolved = unknown.append_transition(Transition::new(
        checkpoint(4)?,
        State::Completed(evidence.clone()),
    ))?;
    let folded =
        resolved.append_transition(Transition::new(checkpoint(4)?, State::Finalized(evidence)))?;
    rows.clear();
    calls::append(&mut rows, root, &folded, unknown.transitions().len())?;
    let [RowDelta::Call(terminal), RowDelta::Command(fold)] = rows.as_slice() else {
        return Err("expected a single operator settlement and its fold".into());
    };
    assert_eq!(terminal.phase, CallPhase::Settled(CallOutcome::Completed));
    phases.push(terminal.clone());
    let retained = RuntimeOperationLedger::call_from_rows(&phases)?;
    assert_eq!(retained, resolved);
    assert_eq!(
        restore_progress(retained, Some(decode(&fold.record)?))?,
        folded
    );
    Ok(())
}

#[test]
fn compaction_recovery_settles_only_at_epoch_decision_and_keeps_usage() -> TestResult {
    let workflow = crate::SessionWorkflowId::new([42; 32])?;
    let root = RootId::SessionWorkflow(workflow);
    let usage = Usage::new(5, 1, 0, 0, 0);
    let response = ModelResponse::new(
        vec![],
        FinishDetails::new(FinishReason::Stop, None),
        Some(usage),
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"summary"])?,
    );
    let summary = runtime_component(RuntimeComponentKind::Operation, encode(&response)?)?;
    let provider = Record::new(
        2,
        Kind::Provider {
            root,
            attempt_id: AttemptId::try_from(Uuid::from_u128(5))?,
        },
        runtime_component(RuntimeComponentKind::Operation, b"request".to_vec())?,
        vec![
            Transition::new(
                compaction_checkpoint_id(workflow, b"prepared")?,
                State::Prepared,
            ),
            Transition::new(
                compaction_checkpoint_id(workflow, b"dispatched")?,
                State::Dispatched,
            ),
            Transition::new(
                compaction_checkpoint_id(workflow, b"completed")?,
                State::Completed(summary.clone()),
            ),
        ],
    )?;
    let ledger = RuntimeOperationLedger::new(vec![], vec![provider.clone()])?;
    let mut rows = vec![];
    attempts::append(&mut rows, root, &ledger, &provider, 2)?;
    assert!(matches!(rows.as_slice(), [RowDelta::Command(_)]));
    for (role, outcome) in [
        (
            b"abandonment-evidence".as_slice(),
            AttemptOutcome::CompactionNotApplied,
        ),
        (b"success".as_slice(), AttemptOutcome::Completed),
    ] {
        rows.clear();
        let closed = provider.append_transition(Transition::new(
            compaction_checkpoint_id(workflow, role)?,
            State::Finalized(summary.clone()),
        ))?;
        attempts::append(&mut rows, root, &ledger, &closed, 3)?;
        let [RowDelta::Attempt(settlement), RowDelta::Command(_)] = rows.as_slice() else {
            return Err("expected a single paid settlement and its fold".into());
        };
        assert_eq!(
            settlement.phase,
            AttemptPhase::Settled {
                outcome,
                usage: Some(encode(&usage)?)
            }
        );
    }
    Ok(())
}
