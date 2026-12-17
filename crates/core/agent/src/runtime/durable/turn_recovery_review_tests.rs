//! Review pins for the root-only and uncommitted ordinary-effect cuts.

#[path = "turn_recovery/provider_attempt_tests.rs"]
mod provider_attempt_tests;

use super::*;
use crate::RuntimeCanonicalState;
use plakous_model::CanonicalHistory;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn a_landed_round_can_only_finish_its_admitted_root() -> TestResult {
    let head = super::super::tests::landed_round_abandonment::completed_text_round_cut().await?;
    assert_eq!(
        checkpoint_recovery_verdict(&head),
        CheckpointRecoveryVerdict::Finish
    );
    assert!(recovery_verdict(None, &head, DecisionBarrier::Restore).refuses());
    let mut other = head.open_root().ok_or("open turn")?.clone();
    other.root.command = CommandId::new("other:turn")?;
    assert!(recovery_verdict(Some(&other), &head, DecisionBarrier::Restore).refuses());
    Ok(())
}

pub(in crate::runtime::durable) fn checkpoint_with_review_state(
    source: &DriverState,
    records: Vec<DurableOperationRecord>,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<DriverState> {
    checkpoint_with_review_commands(
        source,
        source.ledger().commands().into_iter().cloned().collect(),
        records,
        history,
        reverse_obligations,
    )
}

pub(super) fn checkpoint_with_review_commands(
    source: &DriverState,
    commands: Vec<DurableCommandRecord>,
    records: Vec<DurableOperationRecord>,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<DriverState> {
    let ledger = RuntimeOperationLedger::new(commands, records)?;
    checkpoint_with_review_ledger(source, ledger, history, reverse_obligations)
}

fn checkpoint_with_review_ledger(
    prior: &DriverState,
    ledger: RuntimeOperationLedger,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<DriverState> {
    let RuntimeLifecycle::Working { root, .. } = prior.lifecycle() else {
        return Err("working root".into());
    };
    let RuntimeWorkingRoot::Turn { turn_id, .. } = root else {
        return Err("turn root".into());
    };
    let mut lifecycle = working_lifecycle(*turn_id, &ledger)?;
    let open_root = if let RuntimeLifecycle::Working {
        root: working_root, ..
    } = &mut lifecycle
    {
        *working_root = *root;
        prior.open_root().cloned()
    } else {
        None
    };
    if reverse_obligations {
        let RuntimeLifecycle::Working { obligations, .. } = &mut lifecycle else {
            return Err("working obligations".into());
        };
        obligations.reverse();
    }
    let canonical = RuntimeCanonicalState::new(
        prior.canonical().stable_prefix().clone(),
        history,
        prior.canonical().working().clone(),
        prior.canonical().context().clone(),
    )?;
    Ok(DriverState::new(
        prior.provenance().clone(),
        prior.topology(),
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        canonical,
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        prior.provider_state().cloned(),
        prior.interpreter_observation().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?
    .with_history_epoch(prior.history_epoch())
    .with_open_root(open_root))
}
