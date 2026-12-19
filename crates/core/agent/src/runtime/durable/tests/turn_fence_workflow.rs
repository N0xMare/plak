use super::*;
use crate::feed::{FeedCompactReason, FeedFact, FeedWorkflowKind};
use crate::runtime::operation_record::is_accepted_root;
use crate::runtime::operation_record::typed;
use crate::runtime::{AbandonedTurnClaim, AbandonmentCause};

#[tokio::test]
async fn turn_fence_workflow_after_recovery_required_closes_the_turn_not_an_endpoint() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let (agent, source) = seeded_compaction_source(
        &sessions,
        Arc::clone(&workspace),
        "create:turn-fence-workflow",
        91_150,
    )
    .await?;
    let operation = "compact:turn-fence-workflow";
    let identity = DurableCompactionIdentity::new(operation, source)?;
    let (builder, model) = recovery_compaction_fixture(
        Arc::clone(&workspace),
        CompactionFixtureOutcome::AmbiguousFailure(ModelError::new(
            ModelErrorKind::OutcomeUnknown,
            "summary outcome is uncertain",
        )),
    )?;
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            operation.to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Manual,
            builder,
        ))
        .await
        .map_err(|_| "compaction endpoint")?;
    assert!(matches!(
        outcome,
        AgentCompactSessionOutcome::RecoveryRequired { .. }
    ));
    let working =
        DriverState::from_rows(&lock_mutex(&store.state).at(identity.dispatched_checkpoint)?)?;
    let root_command = working
        .ledger()
        .commands()
        .into_iter()
        .rev()
        .find(|command| is_accepted_root(command))
        .ok_or("root command")?;
    let turn_id = root_command.turn_id().ok_or("root turn")?;
    // Seed the live-written shape: an in-turn fold remains open after the
    // root's RecoveryRequired publication leaves a SessionWorkflow head.
    let mut original_terminal = None;
    let records = working
        .ledger()
        .operations()
        .into_iter()
        .map(|record| {
            let mut operation = record.operation().clone();
            match &mut operation {
                Operation::Workflow(workflow) if workflow.workflow == identity.workflow_id => {
                    let typed::CompactionRequest::Paid(paid) = &mut workflow.request else {
                        return Err("paid workflow request".into());
                    };
                    paid.turn_fence = true;
                }
                Operation::Command(command) if command.turn == Some(turn_id) => {
                    let Some(CommandPhase::Closed(CommandReport::Terminal(terminal))) =
                        command.phases.last_mut()
                    else {
                        return Err("root terminal".into());
                    };
                    terminal.outcome = DurableTerminalOutcome::RecoveryRequired(
                        DurableAgentError::from_error(&AgentError::new(
                            AgentErrorKind::OutcomeUnknown,
                            "turn-fence compaction remains uncertain",
                        ))?,
                    );
                    original_terminal = Some(DurableTerminalResultRecord::clone(terminal));
                }
                _ => {}
            }
            Ok(LedgerOperation::new(operation))
        })
        .collect::<TestResult<Vec<_>>>()?;
    let cut = checkpoint_with_compaction_records(&working, identity, records)?;
    assert!(matches!(
        cut.lifecycle(),
        RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::SessionWorkflow(_),
            ..
        }
    ));
    let _ = agent.shutdown().await;
    store.rewind(cut.id())?;
    {
        // Only the workflow request and the command terminal differ from the
        // real dispatch cut. Keep the live-written attempt and history rows.
        let mut state = lock_mutex(&store.state);
        let prior = DriverState::from_rows(&state.at(source.checkpoint_id)?)?;
        // No commit rewrites a closed root's terminal in place, so write its
        // command row as a commit that first records the root would.
        let unwritten = checkpoint_with_compaction_records(
            &prior,
            identity,
            prior
                .ledger()
                .operations()
                .into_iter()
                .filter(|record| Some(record.operation_id()) != root_command.op())
                .cloned()
                .collect(),
        )?;
        let rows = state.live.as_mut().ok_or("dispatch cut")?;
        for change in crate::runtime::operation_record::operation_rows(&unwritten, &cut)? {
            if let crate::session::rows::RowDelta::Command(command) = change {
                let stored = rows
                    .commands
                    .iter_mut()
                    .find(|row| row.command == command.command)
                    .ok_or("missing workflow command")?;
                *stored = command;
            }
        }
    }
    let restart = artifact_test_model(0, 91_200)?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open(
            "open:turn-fence-workflow",
            DurableSessionAddress::new(source.session_id, source.branch_id, cut.id()),
            durable_artifact_test_builder(workspace, Arc::clone(&restart)),
        )
        .await
        .map_err(|error| format!("turn-fence open: {}", error.message()))?
    else {
        return Err("turn fence did not close".into());
    };
    let report = reopened.abandoned_turn().ok_or("abandonment report")?;
    assert_eq!(report.claim(), AbandonedTurnClaim::CompactionNotApplied);
    assert_eq!(report.cause(), AbandonmentCause::Interrupted);
    let terminal = terminal_record_at_checkpoint(
        &reopened.checkpoint(),
        &CommandId::new(root_command.command_id())?,
    )?;
    let mut enriched = terminal.clone();
    assert_eq!(enriched.abandonment.take().as_ref(), Some(report));
    assert_eq!(Some(enriched), original_terminal);
    let facts = crate::feed::facts::commit_facts(&cut, &reopened.checkpoint())?;
    assert!(
        !facts
            .iter()
            .any(|fact| matches!(fact, FeedFact::TurnTerminal { .. }))
    );
    assert!(facts.iter().any(|fact| matches!(
        fact,
        FeedFact::WorkflowSettled {
            kind: FeedWorkflowKind::Compact {
                reason: FeedCompactReason::TurnFence
            },
            ..
        }
    )));
    assert_eq!(model.starts.load(Ordering::Acquire), 1);
    assert_eq!(restart.calls.load(Ordering::Acquire), 0);
    reopened.shutdown().await?;
    Ok(())
}
