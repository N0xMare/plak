use super::require_one_phase_per_commit;
use crate::RuntimeOperationLedger;
use crate::runtime::DurableActorCommandEffect;
use crate::runtime::LedgerOperation;
use crate::runtime::ledger_fixtures as fx;
use crate::runtime::operation_record::typed::{
    CallPhase, CallReport, CallUnobserved, CommandPhase, CommandReport, Fold, Phase,
};
use plakous_model::{AttemptId, CallId, EntryId, TurnId};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn id<T>(value: u128) -> TestResult<T>
where
    T: TryFrom<uuid::Uuid>,
    T::Error: std::error::Error + 'static,
{
    Ok(T::try_from(uuid::Uuid::from_u128(value))?)
}

/// N6: a candidate that adds `Dispatched` and `Settled` to a mutating effect
/// in one commit is refused, so its dispatch is durable before its executor
/// starts. The pairs that may land together are accepted.
#[test]
fn a_mutating_effects_dispatch_never_shares_a_commit_with_its_settlement() -> TestResult {
    let turn: TurnId = id(0x6_601)?;
    let attempt: AttemptId = id(0x6_602)?;
    let call: CallId = id(0x6_603)?;
    let prepared = fx::mutating_effect(1, turn, attempt, fx::tool_call(call, "probe", "{}")?)?;
    let claimed = LedgerOperation::new(prepared.operation().append([Phase::Call(fx::claimed()?)])?);
    let settled = || -> TestResult<Phase> {
        Ok(Phase::Call(CallPhase::settled(
            CallReport::effect(
                id::<EntryId>(0x6_604)?,
                &Ok(fx::execution(call, "wrote", true)?),
            )?,
            false,
        )))
    };
    let unclaimed = RuntimeOperationLedger::new(Vec::new(), vec![prepared])?;
    let prior = RuntimeOperationLedger::new(Vec::new(), vec![claimed])?;

    // Refused: the dispatch fence and the settlement in one commit, and the
    // claim with the dispatch.
    let together = prior.advance(1, [Phase::Dispatched, settled()?])?;
    assert!(require_one_phase_per_commit(&together.delta_since(&prior).advanced, false).is_err());
    let claim_and_dispatch =
        unclaimed.advance(1, [Phase::Call(fx::claimed()?), Phase::Dispatched])?;
    assert!(
        require_one_phase_per_commit(&claim_and_dispatch.delta_since(&unclaimed).advanced, false)
            .is_err()
    );

    // The live path: each phase in its own commit.
    let dispatched = prior.advance(1, [Phase::Dispatched])?;
    require_one_phase_per_commit(&dispatched.delta_since(&prior).advanced, false)?;
    let completed = dispatched.advance(1, [settled()?])?;
    require_one_phase_per_commit(&completed.delta_since(&dispatched).advanced, false)?;

    // Accepted pairs: a settlement with the fold that keeps it, an unknown
    // outcome with the fold that closes it, and, in an operator's evidence
    // commit, a recovered claim's dispatch with the evidence that settles
    // and folds it.
    let folded = dispatched.advance(1, [settled()?, Phase::Call(CallPhase::Folded(Fold::Kept))])?;
    require_one_phase_per_commit(&folded.delta_since(&dispatched).advanced, false)?;
    let abandoned = dispatched.advance(
        1,
        [
            Phase::Call(CallPhase::Unresolved(CallUnobserved::Abandoned)),
            Phase::Call(CallPhase::Folded(Fold::Abandoned)),
        ],
    )?;
    require_one_phase_per_commit(&abandoned.delta_since(&dispatched).advanced, false)?;
    let recovered = prior.advance(
        1,
        [
            Phase::Dispatched,
            settled()?,
            Phase::Call(CallPhase::Folded(Fold::Kept)),
        ],
    )?;
    // Only a commit that says it is operator evidence lands it: a live
    // path that ran the executor before committing the dispatch cannot.
    assert!(require_one_phase_per_commit(&recovered.delta_since(&prior).advanced, false).is_err());
    require_one_phase_per_commit(&recovered.delta_since(&prior).advanced, true)?;

    // A command's dispatch with its completion.
    let command =
        RuntimeOperationLedger::new(Vec::new(), vec![fx::prepared_command(2, Some(turn))?])?;
    let control = command.advance(
        2,
        [
            Phase::Dispatched,
            Phase::Command(CommandPhase::Settled {
                not_dispatched: false,
                report: CommandReport::Control(DurableActorCommandEffect::CancelRequested),
            }),
        ],
    )?;
    require_one_phase_per_commit(&control.delta_since(&command).advanced, false)?;
    Ok(())
}

/// N6 through `successor_candidate`: a successor that dispatches and
/// settles a mutating effect in one commit is refused before any row is
/// written.
#[test]
fn a_successor_dispatching_and_settling_a_mutation_in_one_commit_is_refused() -> TestResult {
    use crate::internal::rows::Head;
    use crate::runtime::operation_record::working_lifecycle;
    use crate::state_fixture::fixture_with_history_and_ledger;
    use crate::{BranchRevision, CheckpointId, TurnCommand};

    let turn: TurnId = id(0x6_611)?;
    let attempt: AttemptId = id(0x6_612)?;
    let call: CallId = id(0x6_613)?;
    let receipt = crate::runtime::control::command_receipt(
        &TurnCommand::Start {
            command_id: crate::CommandId::new("root:fence")?,
            input: "write".into(),
        },
        1,
        Some(turn),
        DurableActorCommandEffect::Root,
        None,
    )?
    .with_op(1)?;
    let claimed = LedgerOperation::new(
        fx::mutating_effect(2, turn, attempt, fx::tool_call(call, "probe", "{}")?)?
            .operation()
            .append([Phase::Call(fx::claimed()?)])?,
    );
    let ledger = RuntimeOperationLedger::new(
        vec![receipt],
        vec![fx::dispatched_command(1, turn)?, claimed],
    )?;
    let history = plakous_model::CanonicalHistory::default();
    let prior = fixture_with_history_and_ledger(
        history.clone(),
        1,
        true,
        Some(ledger.clone()),
        Some(working_lifecycle(turn, &ledger)?),
    )?;
    let settled = Phase::Call(CallPhase::settled(
        CallReport::effect(
            id::<EntryId>(0x6_614)?,
            &Ok(fx::execution(call, "wrote", true)?),
        )?,
        false,
    ));
    let candidate = |phases: Vec<Phase>| -> TestResult<_> {
        let ledger = prior.ledger().advance(2, phases)?;
        let facts = super::SuccessorFacts {
            checkpoint_id: id::<CheckpointId>(0x6_615)?,
            lifecycle: working_lifecycle(turn, &ledger)?,
            history: history.clone(),
            ledger,
            jobs: prior.jobs().clone(),
            named_state: prior.named_state().clone(),
            context: prior.canonical().context().clone(),
            family: None,
        };
        let expected = Head {
            revision: BranchRevision::from_store(prior.topology().branch_revision),
            checkpoint: prior.id(),
        };
        Ok(super::successor_candidate(&prior, facts, expected, false))
    };
    let refused = candidate(vec![Phase::Dispatched, settled])?
        .err()
        .ok_or("a dispatch and its settlement were committed together")?;
    assert_eq!(
        refused.message(),
        "checkpoint successor commits an operation's phases together"
    );
    assert!(candidate(vec![Phase::Dispatched])?.is_ok());
    Ok(())
}
