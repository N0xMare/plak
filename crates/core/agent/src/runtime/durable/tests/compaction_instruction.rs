use super::*;
use crate::runtime::compaction::instruction::CompactionInstruction;

async fn fold_once(
    agent: &Agent,
    workspace: Arc<WorkspacePolicy>,
    operation: &str,
    fixture: CompactionFixtureOutcome,
    instruction: CompactionInstruction,
) -> TestResult<AgentCompactSessionOutcome> {
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    let identity = DurableCompactionIdentity::new(operation, source)?;
    let (mut builder, model) = recovery_compaction_fixture(workspace, fixture)?;
    if !agent
        .checkpoint()
        .canonical()
        .stable_prefix()
        .tools()
        .is_empty()
    {
        let registry = oversized_tool_registry(&[])?;
        let configured = configured_test_model(
            model.clone(),
            model.scripted.descriptor().clone(),
            builder.initial_model_authority.clone(),
            &registry,
            LocalDurabilityDisposition::DurableRequired,
            ContextAdmissionRequirement::AnyBounded,
        )?;
        builder.provider_configuration = Arc::new(configured.configuration().clone());
        builder.tool_bindings = ToolExecutorBindings::capture(&registry);
        builder.tools = registry;
    }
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
        .map_err(|error| format!("compact rejected: {error:?}"))?;
    assert_eq!(
        model.starts.load(Ordering::Acquire),
        1,
        "one dispatch per fold"
    );
    let checkpoint = agent.checkpoint();
    let ledger = checkpoint.ledger();
    let operations = decode_paid_compaction_operations(&checkpoint, identity)?;
    let last = operations
        .request
        .request
        .input()
        .history()
        .segments()
        .iter()
        .last()
        .ok_or("instruction missing")?;
    let ContentBlock::Text(text) = &last.items()[0].blocks()[0] else {
        return Err("instruction is not text".into());
    };
    assert_eq!(text.text(), instruction.text());
    let provider = ledger
        .operation(operations.provider.0)
        .ok_or("provider missing")?;
    assert_eq!(
        provider
            .phase_kinds()
            .into_iter()
            .filter(|kind| *kind == PhaseKind::Dispatched)
            .count(),
        1
    );
    Ok(outcome)
}

#[tokio::test]
async fn response_free_tight_failure_keeps_length_selection_across_reopen_and_retention()
-> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let (agent, _) = seeded_compaction_source(
        &sessions,
        Arc::clone(&workspace),
        "create:overrun-tight",
        191_000,
    )
    .await?;
    assert!(matches!(
        fold_once(
            &agent,
            Arc::clone(&workspace),
            "compact:overrun-standard",
            CompactionFixtureOutcome::LengthSummary,
            CompactionInstruction::Standard,
        )
        .await?,
        AgentCompactSessionOutcome::Failed { .. }
    ));
    assert!(matches!(
        fold_once(
            &agent,
            Arc::clone(&workspace),
            "compact:tight-rate-limited",
            CompactionFixtureOutcome::ProviderError(ModelError::new(
                ModelErrorKind::RateLimited,
                "fixture dispatched 429",
            )),
            CompactionInstruction::Tight,
        )
        .await?,
        AgentCompactSessionOutcome::Failed { .. }
    ));
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    agent.shutdown().await?;
    let reopened = sessions
        .open(
            "open:overrun-tight",
            source,
            durable_artifact_test_builder(Arc::clone(&workspace), artifact_test_model(0, 192_000)?),
        )
        .await?;
    let DurableRuntimeOpen::Opened(agent) = reopened else {
        return Err("finalized overrun must reopen without an obligation".into());
    };
    assert!(matches!(
        agent
            .prompt("new work after overrun")
            .await?
            .result()
            .await?
            .outcome(),
        TurnResultOutcome::Completed(_)
    ));
    let retained = crate::runtime::operation_record::retain_quiescent_ledger(
        agent.checkpoint().ledger(),
        &BTreeSet::new(),
    )?;
    assert_eq!(
        CompactionInstruction::for_ledger(&retained).text(),
        CompactionInstruction::Tight.text()
    );
    assert!(matches!(
        fold_once(
            &agent,
            Arc::clone(&workspace),
            "compact:overrun-tight",
            CompactionFixtureOutcome::EmptySummary,
            CompactionInstruction::Tight,
        )
        .await?,
        AgentCompactSessionOutcome::Failed { .. }
    ));
    assert!(matches!(
        agent
            .prompt("work after completed non-Length failure")
            .await?
            .result()
            .await?
            .outcome(),
        TurnResultOutcome::Completed(_)
    ));
    assert!(matches!(
        fold_once(
            &agent,
            workspace,
            "compact:standard-again",
            CompactionFixtureOutcome::Summary,
            CompactionInstruction::Standard,
        )
        .await?,
        AgentCompactSessionOutcome::Compacted { .. }
    ));
    agent.shutdown().await?;
    Ok(())
}

async fn completed_turn(agent: &Agent, prompt: &str) -> TestResult {
    let result = agent.prompt(prompt).await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{prompt}: {:?}",
        result.outcome()
    );
    Ok(())
}

/// N9: 50 compactions and a turn, then receipts up to the high-water mark:
/// the driver's own retention commit drops the old compaction operations
/// through the store, which deletes exactly their progress rows, and the
/// session reopens holding the attempt the next turn reads.
#[tokio::test]
async fn retention_after_fifty_compactions_forgets_exactly_the_dropped_progress_rows() -> TestResult
{
    use crate::runtime::operation_record::{
        LEDGER_RETENTION_HIGH_WATER, recorded_provider_response,
    };

    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let (agent, _) = seeded_compaction_source(
        &sessions,
        Arc::clone(&workspace),
        "create:fifty-compactions",
        193_000,
    )
    .await?;
    for n in 0..50 {
        let head = agent.checkpoint().id();
        let (builder, _) = recovery_compaction_fixture(
            Arc::clone(&workspace),
            CompactionFixtureOutcome::ProviderError(ModelError::new(
                ModelErrorKind::RateLimited,
                "fixture dispatched 429",
            )),
        )?;
        agent
            .session_endpoint()
            .compact_session(AgentCompactSessionRequest::new(
                format!("compact:fifty-{n}"),
                agent.session_id(),
                agent.branch_id(),
                head,
                AgentCompactionReason::Manual,
                builder,
            ))
            .await
            .map_err(|error| format!("compact {n} rejected: {error:?}"))?;
    }
    let compactions = agent
        .checkpoint()
        .ledger()
        .operations()
        .into_iter()
        .filter(|record| record.operation().as_workflow().is_some())
        .map(LedgerOperation::operation_id)
        .collect::<Vec<_>>();
    assert_eq!(compactions.len(), 50);
    // A turn after the folds makes them earlier turns' evidence.
    completed_turn(&agent, "after fifty folds 0").await?;
    // Rejected receipts bring the ledger to its high-water mark.
    let ledger = agent.checkpoint().ledger().clone();
    let fill = LEDGER_RETENTION_HIGH_WATER - ledger.command_count() - ledger.operation_count();
    for index in 0..fill {
        let submission = agent
            .command(TurnCommand::Start {
                command_id: CommandId::new(format!("fill:{index}"))?,
                input: String::new().into(),
            })
            .await?;
        assert!(submission.acknowledgement().rejection().is_some());
    }
    for turn in 1..3 {
        completed_turn(&agent, &format!("after fifty folds {turn}")).await?;
    }
    let checkpoint = agent.checkpoint();
    let dropped = compactions
        .iter()
        .copied()
        .filter(|op| checkpoint.ledger().operation(*op).is_none())
        .collect::<Vec<_>>();
    assert_eq!(dropped, compactions, "retention kept a compaction");
    agent.shutdown().await?;
    let live = lock_mutex(&store.state).live.clone().ok_or("live rows")?;
    // Every progress row names an operation the head still holds.
    for row in &live.commands {
        if let Some(op) = row.command.strip_prefix('@') {
            let op = op.parse::<u64>()?;
            assert!(!dropped.contains(&op), "tombstone row @{op} kept");
            assert!(
                checkpoint.ledger().operation(op).is_some(),
                "orphan row @{op}"
            );
        }
    }
    // The next turn's previous-response metadata comes from the latest round.
    let latest_round = checkpoint
        .ledger()
        .operations()
        .into_iter()
        .rev()
        .find(|record| recorded_provider_response(record).is_some())
        .ok_or("no recorded round")?;
    let reopened = DriverState::from_rows(&live)?;
    let kept = reopened
        .ledger()
        .operation(latest_round.operation_id())
        .ok_or("retention dropped the attempt the next turn reads")?;
    assert_eq!(kept, latest_round);
    Ok(())
}
