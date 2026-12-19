//! A decision request carries the whole provider request, so it is held to
//! the operation request bound, not to a non-operation component's.

use super::*;

/// Turns that answer before the decision turn, each with a one-MiB prompt.
const SEED_TURNS: usize = 5;
const SEED_PROMPT_BYTES: usize = 1024 * 1024;

/// Over a history of more than five MiB, a turn still pauses for an effect
/// decision; the paused turn reopens from the SQLite store and completes.
#[tokio::test]
async fn a_decision_over_a_five_mib_history_pauses_and_resumes_after_reopen() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let account = b"large-decision-account";
    let (descriptor, authority) = scripted_authority(descriptor()?, account)?;
    let model = Arc::new(DecisionModel {
        scripted: Arc::new(
            plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
                .with_runtime_authority(authority)
                .with_context_observation(crate::test_model::context_observation()?),
        ),
        calls: AtomicUsize::new(0),
        tool_call: SEED_TURNS,
    });
    let binding = || {
        decision_runtime_binding_for(
            Arc::clone(&workspace),
            descriptor.clone(),
            account,
            Arc::clone(&model),
        )
    };
    let store = Probe::new(memory_store()?, Cut::DecisionRequired);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:large-decision")?,
            binding()?,
        ))
        .await?;
    for turn in 0..SEED_TURNS {
        let prompt = format!("{turn}").repeat(SEED_PROMPT_BYTES);
        let result = session.agent().prompt(prompt).await?.result().await?;
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "seed turn {turn}: {:?}",
            result.outcome()
        );
    }
    let session_id = session.locator().session_id();
    let seeded = DriverState::from_rows(&store.open(session_id).await?)?;
    let history = serde_json::to_vec(seeded.canonical().history())?.len();
    assert!(history > 5 * 1024 * 1024, "history is {history} bytes");

    let original = session.agent().prompt("ask for a decision").await?;
    let original_turn = original.id();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(rows) = store.open(session_id).await
                && DriverState::from_rows(&rows).is_ok_and(|head| {
                    matches!(
                        head.lifecycle(),
                        RuntimeLifecycle::Working {
                            recovery_phase: WorkingRecoveryPhase::EffectDecision,
                            ..
                        }
                    )
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let working = session.locator();
    // The cancel's commit is refused, so the head stays at the decision.
    assert!(original.control().cancel().await.is_err());
    let interrupted = original.result().await?;
    assert!(
        matches!(
            interrupted.outcome(),
            TurnResultOutcome::RecoveryRequired(error)
                if error.kind() == AgentErrorKind::OutcomeUnknown
        ),
        "{:?}",
        interrupted.outcome()
    );
    let _ = session.release().await;
    store.resume_commits();

    let OpenSessionOutcome::RestoredWorking { session, turn, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:large-decision")?,
            working,
            binding()?,
        ))
        .await?
    else {
        return Err("the paused decision was not restored".into());
    };
    assert_eq!(turn.turn_id(), original_turn);
    let decision = turn
        .pending_decision()
        .ok_or("the restored turn has no pending decision")?
        .clone();
    turn.control()
        .allow_effect(
            decision,
            plakous_tools::EffectDecisionAuditId::new("test:large-decision")?,
        )
        .await?;
    let recovered = turn.result().result().await?;
    assert!(
        matches!(recovered.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        recovered.outcome()
    );
    assert_eq!(model.calls.load(Ordering::Acquire), SEED_TURNS + 2);
    session.release().await?;
    Ok(())
}
