use super::*;

pub(super) fn recovery_session_builder(
    workspace: Arc<WorkspacePolicy>,
    model: Arc<RecoveryCompactionModel>,
    authority: RuntimeModelAuthority,
) -> AgentBuilder {
    let descriptor = model.scripted.descriptor().clone();
    let model: Arc<dyn LanguageModel> = model;
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = configured_test_model(
        model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
        ContextAdmissionRequirement::AnyBounded,
    )
    .expect("valid configured recovery session model");
    AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())
                .expect("valid fixture generation limits"),
            ReasoningPolicy::default(),
        ))
        .identity_sources(
            Arc::new(FixedClock::new(
                Timestamp::new(10, 0).expect("valid fixture timestamp"),
            )),
            Arc::new(SystemIdGenerator),
        )
}

pub(super) fn recovery_compaction_fixture(
    workspace: Arc<WorkspacePolicy>,
    recovery: plakous_test_support::ScriptedRecoveryState,
    outcome: CompactionFixtureOutcome,
) -> TestResult<(AgentBuilder, Arc<RecoveryCompactionModel>)> {
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = RecoveryCompactionModel::new(descriptor, authority.clone(), recovery, outcome)?;
    Ok((
        recovery_session_builder(workspace, Arc::clone(&model), authority),
        model,
    ))
}

pub(super) async fn seeded_compaction_source(
    sessions: &DurableSessionRuntime,
    workspace: Arc<WorkspacePolicy>,
    operation_id: &str,
    entry_base: u128,
) -> TestResult<(Agent, DurableSessionAddress)> {
    seeded_compaction_source_with_prompts(
        sessions,
        workspace,
        operation_id,
        entry_base,
        &[
            "older replaceable intent".to_owned(),
            "latest protected intent".to_owned(),
        ],
    )
    .await
}

pub(super) async fn seeded_compaction_source_with_prompts(
    sessions: &DurableSessionRuntime,
    workspace: Arc<WorkspacePolicy>,
    operation_id: &str,
    entry_base: u128,
    prompts: &[String],
) -> TestResult<(Agent, DurableSessionAddress)> {
    let source_model = artifact_test_model(0, entry_base)?;
    let agent = sessions
        .create(
            operation_id,
            durable_artifact_test_builder(workspace, source_model),
        )
        .await?;
    for prompt in prompts {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "source seeding failed: {:?}",
            result.outcome()
        );
    }
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    Ok((agent, source))
}

pub(super) fn checkpoint_with_compaction_records(
    checkpoint: &DriverState,
    identity: DurableCompactionIdentity,
    operations: Vec<DurableOperationRecord>,
) -> TestResult<DriverState> {
    checkpoint_with_compaction_state(
        checkpoint,
        identity,
        operations,
        checkpoint.canonical().clone(),
    )
}

pub(super) fn checkpoint_with_compaction_state(
    checkpoint: &DriverState,
    identity: DurableCompactionIdentity,
    operations: Vec<DurableOperationRecord>,
    canonical: RuntimeCanonicalState,
) -> TestResult<DriverState> {
    let prior = checkpoint;
    let ledger = RuntimeOperationLedger::new(
        prior.ledger().commands().into_iter().cloned().collect(),
        operations,
    )?;
    let lifecycle = if matches!(prior.lifecycle(), RuntimeLifecycle::Quiescent) {
        RuntimeLifecycle::Quiescent
    } else {
        working_lifecycle_for_root(
            ModelOperationRoot::SessionWorkflow(identity.workflow_id),
            &ledger,
        )?
    };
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
    .with_open_root(prior.open_root().cloned()))
}

pub(super) fn checkpoint_with_code_cell_records(
    checkpoint: &DriverState,
    turn_id: TurnId,
    operations: Vec<DurableOperationRecord>,
) -> TestResult<DriverState> {
    let prior = checkpoint;
    let ledger = RuntimeOperationLedger::new(
        prior.ledger().commands().into_iter().cloned().collect(),
        operations,
    )?;
    let lifecycle = working_lifecycle(turn_id, &ledger)?;
    Ok(DriverState::new(
        prior.provenance().clone(),
        prior.topology(),
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        prior.canonical().clone(),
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
    .with_open_root(prior.open_root().cloned()))
}
