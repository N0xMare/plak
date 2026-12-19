use plakous_model::{
    AttemptId, BranchId, CallId, Digest, DigestDomain, SessionId, ToolExecutionOwner, TurnId,
};

use super::{
    DurableEffectEvidenceIdentity, DurableEffectEvidenceRecoveryRequest, DurableSessionAddress,
    ToolCallBlock, ToolExecutionResult, ToolExecutorId, ToolOutcome, ToolResultBlock,
    ToolResultKind, effect_evidence_matches_ledger, retained_evidence_matches,
    terminal_tool_execution, validate_retained_effect,
};
use crate::runtime::LedgerOperation;
use crate::runtime::ledger_fixtures;
use crate::runtime::operation_record::call_rows_at;
use crate::runtime::operation_record::typed::{
    CallPhase, CallReport, CallRequest, CallUnobserved, Operation, Phase, Request,
};
use crate::{CheckpointId, DurableOperationKind, SessionStoreError};

type TestError = Box<dyn std::error::Error>;

fn digest(label: &[u8]) -> Result<Digest, TestError> {
    Ok(Digest::sha256(
        DigestDomain::ProviderOperation,
        2,
        &[label],
    )?)
}

/// One mutating effect carried through `phases` after its prepared one.
fn effect_record(phases: Vec<CallPhase>) -> Result<LedgerOperation, TestError> {
    let prepared = ledger_fixtures::mutating_effect(
        1,
        TurnId::try_from(uuid::Uuid::from_u128(900))?,
        AttemptId::try_from(uuid::Uuid::from_u128(901))?,
        recovery_call()?,
    )?;
    if phases.is_empty() {
        return Ok(prepared);
    }
    Ok(LedgerOperation::new(
        prepared
            .operation()
            .append(phases.into_iter().map(Phase::Call))?,
    ))
}

/// A claim the caller can present, and the digest the ledger binds it by.
fn claimed() -> Result<(CallPhase, Digest), TestError> {
    let phase = ledger_fixtures::claimed()?;
    let CallPhase::Claimed { digest, .. } = phase else {
        return Err("a claim phase".into());
    };
    Ok((phase, digest))
}

#[test]
fn a_prepared_effect_matches_only_an_unclaimed_request() -> Result<(), TestError> {
    let record = effect_record(Vec::new())?;
    // No claim was ever taken, so no claim digest is the only truthful one.
    assert!(effect_evidence_matches_ledger(&record, None, false));
    assert!(effect_evidence_matches_ledger(&record, None, true));
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(digest(b"invented")?),
        false
    ));
    Ok(())
}

#[test]
fn a_claimed_effect_matches_its_own_claim_and_no_other() -> Result<(), TestError> {
    let (evidence, integrity) = claimed()?;
    let record = effect_record(vec![evidence])?;
    assert!(effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        false
    ));
    // A tampered digest is the case the predicate exists for.
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(digest(b"tampered")?),
        false
    ));
    // A missing claim is just as wrong as a wrong one.
    assert!(!effect_evidence_matches_ledger(&record, None, false));
    Ok(())
}

#[test]
fn a_dispatched_effect_needs_both_the_prior_claim_and_the_dispatch() -> Result<(), TestError> {
    let (evidence, integrity) = claimed()?;
    let record = effect_record(vec![evidence, CallPhase::Dispatched])?;
    assert!(effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        true
    ));
    // The ledger says the request went out; a caller claiming it did not is
    // contradicting durable state, not supplying evidence.
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        false
    ));
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(digest(b"tampered")?),
        true
    ));
    assert!(!effect_evidence_matches_ledger(&record, None, true));
    Ok(())
}

#[test]
fn an_unknown_outcome_is_matched_the_same_way_as_a_dispatch() -> Result<(), TestError> {
    let (evidence, integrity) = claimed()?;
    let record = effect_record(vec![
        evidence,
        CallPhase::Dispatched,
        CallPhase::Unresolved(CallUnobserved::Abandoned),
    ])?;
    assert!(effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        true
    ));
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        false
    ));
    Ok(())
}

fn address(checkpoint: u128) -> Result<DurableSessionAddress, TestError> {
    Ok(DurableSessionAddress::new(
        SessionId::try_from(uuid::Uuid::from_u128(700))?,
        BranchId::try_from(uuid::Uuid::from_u128(701))?,
        CheckpointId::try_from(uuid::Uuid::from_u128(checkpoint))?,
    ))
}

#[test]
fn only_the_named_successor_of_the_named_source_answers_for_evidence() -> Result<(), TestError> {
    let request = recovery_request(None)?;
    let identity = DurableEffectEvidenceIdentity::new(&request)?;
    let call = recovery_call()?;
    let (rows, at) = retained_rows(&call, &request, identity)?;
    validate_retained_effect(&rows, at, identity, &request)?;

    let mut foreign = request.clone();
    foreign.source.session_id = SessionId::try_from(uuid::Uuid::from_u128(799))?;
    let mut other_branch = request.clone();
    other_branch.source.branch_id = BranchId::try_from(uuid::Uuid::from_u128(798))?;
    let mut other_source = request.clone();
    other_source.source = address(719)?;
    let mut other_op = request.clone();
    other_op.recovery_operation = 2;
    let mut other_claim = request.clone();
    other_claim.claim_digest = Some(digest(b"invented")?);
    for retry in [foreign, other_branch, other_source, other_op, other_claim] {
        let identity = DurableEffectEvidenceIdentity::new(&retry)?;
        assert!(validate_retained_effect(&rows, at, identity, &retry).is_err());
    }
    Ok(())
}

/// The phase rows of a read-only effect prepared and dispatched before the
/// evidence commit and settled with the presented outcome in it, and that
/// commit's feed sequence.
fn retained_rows(
    call: &ToolCallBlock,
    request: &DurableEffectEvidenceRecoveryRequest,
    identity: DurableEffectEvidenceIdentity,
) -> Result<
    (
        Vec<crate::session::rows::CallPhaseRow>,
        crate::feed::FeedSeq,
    ),
    TestError,
> {
    let outcome = CallReport::effect(
        super::effect_evidence_entry_id(identity.workflow)?,
        &Ok(terminal_tool_execution(call, request)?),
    )?;
    let record = LedgerOperation::new(Operation::new(
        1,
        &DurableOperationKind::Effect {
            turn_id: TurnId::try_from(uuid::Uuid::from_u128(900))?,
            attempt_id: AttemptId::try_from(uuid::Uuid::from_u128(901))?,
            call_id: call.call_id(),
            source_index: 0,
        },
        Request::Call(CallRequest::Read {
            binding: digest(b"call")?,
            call: Box::new(call.clone()),
        }),
        vec![
            Phase::Call(CallPhase::Prepared),
            Phase::Dispatched,
            Phase::Call(CallPhase::settled(outcome, false)),
        ],
    )?);
    Ok((
        call_rows_at(&record, &[1, 2, 3])?,
        crate::feed::FeedSeq::new(3),
    ))
}

/// N10: a retry after the head moved answers only from a settlement the
/// evidence commit itself wrote, with the outcome now presented.
#[test]
fn a_retry_answers_only_from_the_evidence_commits_own_settlement() -> Result<(), TestError> {
    let request = recovery_request(None)?;
    let identity = DurableEffectEvidenceIdentity::new(&request)?;
    let call = recovery_call()?;
    let (rows, at) = retained_rows(&call, &request, identity)?;
    validate_retained_effect(&rows, at, identity, &request)?;
    // The same settlement read at another commit was committed elsewhere.
    for elsewhere in [2, 4] {
        let error = validate_retained_effect(
            &rows,
            crate::feed::FeedSeq::new(elsewhere),
            identity,
            &request,
        )
        .err()
        .ok_or("a settlement of another commit answered")?;
        assert_eq!(
            error.store_error(),
            Some(SessionStoreError::corrupt()),
            "{error}"
        );
    }
    // The evidence commit's own settlement with another outcome conflicts.
    let mut other = request.clone();
    other.outcome = ToolOutcome::success_text("another outcome")?;
    let error = validate_retained_effect(&rows, at, identity, &other)
        .err()
        .ok_or("a different outcome answered")?;
    assert_eq!(
        error.store_error(),
        Some(SessionStoreError::IdentityConflict)
    );
    Ok(())
}

fn execution(text: &str, dispatched: bool) -> Result<ToolExecutionResult, TestError> {
    let result = ToolResultBlock::new(
        CallId::try_from(uuid::Uuid::from_u128(902))?,
        ToolExecutionOwner::Local,
        ToolResultKind::Success,
        vec![plakous_model::ToolResultPart::Text(
            plakous_model::TextBlock::new(text, None)?,
        )],
        plakous_model::ToolCorrelation::default(),
    )?;
    Ok(ToolExecutionResult::new(result, dispatched))
}

#[test]
fn retained_evidence_answers_only_for_the_same_outcome() -> Result<(), TestError> {
    let expected = execution("the tool wrote the file", true)?;
    let same = execution("the tool wrote the file", true)?;
    assert!(retained_evidence_matches(&same, &expected));

    // Tampered content under the right tag is the conflict this catches.
    let tampered = execution("the tool wrote a different file", true)?;
    assert!(!retained_evidence_matches(&tampered, &expected));

    // The same result claimed as never dispatched is a different fact.
    let undispatched = execution("the tool wrote the file", false)?;
    assert!(!retained_evidence_matches(&undispatched, &expected));

    Ok(())
}

fn recovery_call() -> Result<ToolCallBlock, TestError> {
    Ok(ToolCallBlock::new(
        CallId::try_from(uuid::Uuid::from_u128(902))?,
        plakous_model::ToolName::new("await_agents")?,
        ToolExecutionOwner::Local,
        plakous_model::ToolCallState::Requested,
        plakous_model::ToolCorrelation::default(),
        "{}",
    )?)
}

fn recovery_request(
    subject: Option<&str>,
) -> Result<DurableEffectEvidenceRecoveryRequest, TestError> {
    let outcome = ToolOutcome::success_text("woken")?;
    let outcome = match subject {
        Some(subject) => outcome.with_presentation_subject(subject),
        None => outcome,
    };
    Ok(DurableEffectEvidenceRecoveryRequest::new(
        "effect-evidence-1",
        address(710)?,
        1,
        None,
        true,
        ToolExecutorId::new("local.executor")?,
        outcome,
    )?)
}

#[tokio::test]
async fn prepared_undispatched_cut_refuses_external_success_evidence() -> Result<(), TestError> {
    use crate::runtime::durable::tests::{
        SessionUpdateFixtureMode, landed_round_abandonment::completed_tool_round_cut,
    };
    use crate::runtime::durable::turn_recovery::review_tests::checkpoint_with_review_state;
    let source =
        completed_tool_round_cut(SessionUpdateFixtureMode::JoinedForeground, false, false).await?;
    let effect = source
        .ledger()
        .operations()
        .into_iter()
        .find(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
        .ok_or("effect")?;
    let call = super::decode_effect_call(effect)?.into_call();
    let rejected = LedgerOperation::new(Operation::new(
        effect.operation_id(),
        effect.kind(),
        Request::Call(CallRequest::Undispatched {
            binding: digest(b"undispatched")?,
            call: Box::new(call),
            result_entry: plakous_model::EntryId::try_from(uuid::Uuid::from_u128(0xEFFF))?,
            execution: Box::new(execution("not dispatched", false)?),
        }),
        vec![Phase::Call(CallPhase::Prepared)],
    )?);
    let records = source
        .ledger()
        .operations()
        .into_iter()
        .map(|record| {
            if record.operation_id() == effect.operation_id() {
                rejected.clone()
            } else {
                record.clone()
            }
        })
        .collect();
    let cut = checkpoint_with_review_state(
        &source,
        records,
        source.canonical().history().clone(),
        false,
    )?;
    let topology = cut.topology();
    let external = DurableEffectEvidenceRecoveryRequest::new(
        "evidence:undispatched",
        DurableSessionAddress::new(topology.session_id, topology.branch_id, cut.id()),
        effect.operation_id(),
        None,
        true,
        ToolExecutorId::new("probe.executor")?,
        ToolOutcome::success_text("invented external success")?,
    )?;
    let identity = DurableEffectEvidenceIdentity::new(&external)?;
    assert!(matches!(
        super::prepare_effect_evidence_publication(&cut, identity, &external)?,
        super::EffectEvidencePreparation::Conflict
    ));
    Ok(())
}

#[test]
fn recovered_terminal_execution_carries_the_presentation_subject() -> Result<(), TestError> {
    let call = recovery_call()?;
    let execution = terminal_tool_execution(&call, &recovery_request(Some("c1,c2"))?)?;
    assert_eq!(execution.presentation_subject.as_deref(), Some("c1,c2"));

    let bare = terminal_tool_execution(&call, &recovery_request(None)?)?;
    assert_eq!(bare.presentation_subject.as_deref(), None);
    // Same canonical result and dispatch. The subject is not evidence.
    assert!(retained_evidence_matches(&bare, &execution));
    Ok(())
}

#[test]
fn an_already_terminal_effect_matches_nothing() -> Result<(), TestError> {
    let (evidence, integrity) = claimed()?;
    let record = effect_record(vec![
        evidence,
        CallPhase::Dispatched,
        CallPhase::settled(
            CallReport::effect(
                plakous_model::EntryId::try_from(uuid::Uuid::from_u128(0xEFFD))?,
                &Ok(execution("outcome", true)?),
            )?,
            false,
        ),
    ])?;
    // A completed effect is answered by retained call rows, never by fresh
    // evidence; letting evidence match here would overwrite a settled fact.
    assert!(!effect_evidence_matches_ledger(
        &record,
        Some(integrity),
        true
    ));
    assert!(!effect_evidence_matches_ledger(&record, None, false));
    Ok(())
}
