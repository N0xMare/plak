use super::*;
use crate::AgentError;
use plakous_model::{
    Actor, ContentBlock, ConversationItem, Digest, DigestDomain, EntryId, FinishDetails,
    FinishReason, ModelError, ModelErrorKind, Provenance, TextBlock,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn response() -> Result<ModelResponse, Box<dyn std::error::Error>> {
    Ok(ModelResponse::new(
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(0xA2_01))?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new("done", None)?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        Some(Usage::new(11, 3, 0, 0, 0)),
        Some("resp-a2".into()),
        Digest::sha256(DigestDomain::Blob, 1, &[b"a2-plan"])?,
    ))
}

fn failure(kind: ModelErrorKind) -> Result<DurableAgentError, AgentError> {
    DurableAgentError::from_error(&AgentError::from_model(ModelError::new(
        kind,
        "attempt failed",
    )))
}

fn budgets() -> TurnBudgets {
    TurnBudgets {
        output_limit_retry_taken: true,
        content_filter_retry_spent: true,
        overflow_recovery_taken: false,
        paid_fold_spent: true,
        pressure_fold_spent: false,
        model_rounds: 3,
    }
}

#[test]
fn every_decision_round_trips_through_its_exact_canonical_bytes() -> TestResult {
    let fail = RoundDecision::FailTurn(FailTurnShape {
        failure: failure(ModelErrorKind::ContextLimit)?,
        prompt_withheld: true,
        remedy: Some(DecidedRemedy::ResendShorter),
    });
    for (result, decision) in [
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::Terminal,
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::Continue,
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::ToolBatch,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContextLimit)?),
            fail,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::OutputLimit)?),
            RoundDecision::RetryOutputLimit,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContentFilteredIncomplete)?),
            RoundDecision::RetryContentFilter,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContextLimit)?),
            RoundDecision::OverflowFold,
        ),
    ] {
        let steering = if decision == RoundDecision::Terminal {
            Vec::new()
        } else {
            vec![OperationId(4), OperationId(9)]
        };
        let outcome = ProviderOutcome {
            result,
            usage: Some(Usage::new(7, 2, 0, 0, 0)),
            decision,
            budgets: budgets(),
            steering,
        };
        let bytes = serde_json::to_vec(&outcome)?;
        assert_eq!(
            crate::manifest::decode_exact::<ProviderOutcome>(&bytes),
            Some(outcome)
        );
    }
    Ok(())
}

#[test]
fn an_incoherent_decision_is_corrupt() -> TestResult {
    for (result, decision, steering) in [
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::Protocol)?),
            RoundDecision::Terminal,
            Vec::new(),
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::Protocol)?),
            RoundDecision::ToolBatch,
            Vec::new(),
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::Protocol)?),
            RoundDecision::Continue,
            Vec::new(),
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::RetryOutputLimit,
            Vec::new(),
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::RetryContentFilter,
            Vec::new(),
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::OverflowFold,
            Vec::new(),
        ),
    ] {
        let outcome = ProviderOutcome {
            result,
            usage: None,
            decision,
            budgets: TurnBudgets::default(),
            steering,
        };
        let root = ModelOperationRoot::Turn(plakous_model::TurnId::try_from(
            uuid::Uuid::from_u128(0xA2_02),
        )?);
        assert!(
            !super::super::typed::AttemptEvidence::Round(Box::new(outcome.clone()))
                .belongs_to(root),
            "{:?}",
            outcome.decision
        );
    }
    Ok(())
}

/// The frozen bytes of one record per decision, as an attempt's typed
/// evidence holds it since epoch 43. A change here is an epoch bump, never a
/// silent re-pin.
#[test]
fn one_record_per_decision_has_frozen_bytes() -> TestResult {
    const GOLDEN: [&str; 7] = [
        "16731853b0f2b1100042b5c2081d7761d2d875ad7b980dbf450a95234e914297",
        "379661cf92f0b49a2c8a19110d6edcf98c154fac0d49d952f62823c1d432588a",
        "aee5a46336acf00f012eb8ced75935ebf11ff8365beb386730408449bbd60944",
        "d37a799e3a336c1608f8b93905cbdd2e81f0fd2d154c0d53233248df5e113c4c",
        "d55ace338052b453bd33672f799deaebe84d7d47ce5b3e454cd0be64b0e891e6",
        "0b8c0d558fd5834e69a5c92017d09964acc0d74cf8d75f8c854ebc955bf1efea",
        "53f8e7024597655f609203719ab12e5873370ff50a7bef6bae5ff426b42b28ac",
    ];
    let fail = RoundDecision::FailTurn(FailTurnShape {
        failure: failure(ModelErrorKind::ContextLimit)?,
        prompt_withheld: true,
        remedy: Some(DecidedRemedy::ResendShorter),
    });
    let mut actual = Vec::new();
    for (result, decision) in [
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::Terminal,
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::Continue,
        ),
        (
            ProviderAttemptResult::Response(response()?),
            RoundDecision::ToolBatch,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContextLimit)?),
            fail,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::OutputLimit)?),
            RoundDecision::RetryOutputLimit,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContentFilteredIncomplete)?),
            RoundDecision::RetryContentFilter,
        ),
        (
            ProviderAttemptResult::Failure(failure(ModelErrorKind::ContextLimit)?),
            RoundDecision::OverflowFold,
        ),
    ] {
        let steering = if decision == RoundDecision::Terminal {
            Vec::new()
        } else {
            vec![OperationId(4)]
        };
        let bytes = serde_json::to_vec(&ProviderOutcome {
            result,
            usage: Some(Usage::new(7, 2, 0, 0, 0)),
            decision,
            budgets: budgets(),
            steering,
        })?;
        let digest = Digest::sha256(DigestDomain::Blob, 1, &[&bytes])?;
        actual.push(digest.bytes().iter().fold(String::new(), |mut text, byte| {
            let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{byte:02x}"));
            text
        }));
    }
    assert_eq!(actual, GOLDEN, "provider outcome golden bytes changed");
    Ok(())
}

#[test]
fn budgets_compare_rounds_against_the_admitted_cap() {
    let budgets = TurnBudgets {
        model_rounds: 4,
        ..TurnBudgets::default()
    };
    assert!(budgets.over_round_cap(3));
    assert!(!budgets.over_round_cap(4));
}
