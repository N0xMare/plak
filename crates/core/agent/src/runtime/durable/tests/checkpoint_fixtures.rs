use super::*;

fn recovery_compaction_builder(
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
    .expect("valid configured recovery compaction model");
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
    fail_prepare_on: Option<usize>,
) -> TestResult<(AgentBuilder, Arc<RecoveryCompactionModel>)> {
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = RecoveryCompactionModel::new(
        descriptor,
        authority.clone(),
        recovery,
        outcome,
        fail_prepare_on,
    )?;
    Ok((
        recovery_compaction_builder(workspace, Arc::clone(&model), authority),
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
    checkpoint: &RuntimeCheckpoint,
    identity: DurableCompactionIdentity,
    operations: Vec<DurableOperationRecord>,
) -> TestResult<RuntimeCheckpoint> {
    checkpoint_with_compaction_state(
        checkpoint,
        identity,
        operations,
        checkpoint.manifest().canonical().clone(),
    )
}

pub(super) fn checkpoint_with_compaction_state(
    checkpoint: &RuntimeCheckpoint,
    identity: DurableCompactionIdentity,
    operations: Vec<DurableOperationRecord>,
    canonical: RuntimeCanonicalState,
) -> TestResult<RuntimeCheckpoint> {
    let prior = checkpoint.manifest();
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
    let old_topology = prior.topology();
    let commit_identity = checkpoint_commit_identity(CheckpointCommitFacts {
        checkpoint_id: old_topology.checkpoint_id,
        parent_checkpoint_id: old_topology
            .parent_checkpoint_id
            .ok_or("working checkpoint omitted its parent")?,
        branch_revision: old_topology.branch_revision,
        lifecycle: &lifecycle,
        history_identity: canonical.history().identity(),
        ledger: &ledger,
        context_identity: canonical.context().identity(),
        named_state: prior.named_state(),
        family_artifact: prior.family_artifact(),
    })?;
    Ok(RuntimeCheckpoint::new(RuntimeManifest::new(
        prior.provenance().clone(),
        RuntimeTopology {
            session_id: old_topology.session_id,
            branch_id: old_topology.branch_id,
            checkpoint_id: old_topology.checkpoint_id,
            parent_checkpoint_id: old_topology.parent_checkpoint_id,
            branch_revision: old_topology.branch_revision,
            fork: old_topology.fork,
            line: old_topology.line,
            line_generation: old_topology.line_generation,
            lease_fence: old_topology.lease_fence,
            commit_identity,
        },
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        canonical,
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        prior.family_artifact().cloned(),
        prior.interpreter_observation().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?)?)
}

// Re-prepare the forged input so decode cannot reject mere request/prepared
// identity drift. Changing user intent is never a permitted result-body elision.
pub(super) fn coherently_malformed_compaction_input(
    checkpoint: &RuntimeCheckpoint,
    identity: DurableCompactionIdentity,
    model: &Arc<RecoveryCompactionModel>,
) -> TestResult<RuntimeCheckpoint> {
    let operations = decode_paid_compaction_operations(checkpoint, identity)?;
    let mut request = operations.request;
    assert_eq!(request.version, 2);
    let mut changed = false;
    let segments = request
        .request
        .input()
        .history()
        .segments()
        .iter()
        .map(|segment| {
            let items = segment
                .items()
                .iter()
                .map(|item| {
                    if !changed && item.actor() == Actor::User {
                        changed = true;
                        Ok(ConversationItem::new(
                            item.id(),
                            item.actor(),
                            vec![ContentBlock::Text(TextBlock::new(
                                "forged older intent",
                                None,
                            )?)],
                            item.provenance(),
                        )?)
                    } else {
                        Ok(item.clone())
                    }
                })
                .collect::<TestResult<Vec<_>>>()?;
            Ok(HistorySegment::new(segment.kind(), items)?)
        })
        .collect::<TestResult<Vec<_>>>()?;
    assert!(changed);
    request.request = ModelRequest::from_parts(
        request.request.stable_prefix().clone(),
        ConversationView::from_shared(
            CanonicalHistory::new(segments)?,
            WorkingProjection::default(),
        ),
        request.request.metadata(),
    )?;
    let descriptor = model.scripted.descriptor();
    let plan = descriptor.validate_request(request.request.clone(), ValidationMode::Strict)?;
    let authority = operations.prepared.authority_evidence().clone();
    let prepared = Arc::clone(model).prepare_call(
        plan,
        ModelPreparationContext::new(authority, Timestamp::new(10, 0)?),
    )?;
    let mut records = checkpoint
        .manifest()
        .ledger()
        .operations()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    for (operation, bytes) in [
        (operations.compaction, serde_json::to_vec(&request)?),
        (operations.provider, serde_json::to_vec(prepared.record())?),
    ] {
        let record = records
            .iter_mut()
            .find(|record| record.operation_id() == operation.0)
            .ok_or("coherent mutation operation missing")?;
        *record = DurableOperationRecord::new(
            record.operation_id(),
            record.kind().clone(),
            runtime_component(RuntimeComponentKind::Operation, bytes)?,
            record.transitions().to_vec(),
        )?;
    }
    let poisoned = checkpoint_with_compaction_records(checkpoint, identity, records)?;
    let decoded = decode_paid_compaction_operations(&poisoned, identity)?;
    assert_eq!(
        decoded.prepared.projection().request(),
        decoded.request.request.identity()
    );
    assert_ne!(
        decoded.request.request.identity(),
        decode_paid_compaction_operations(checkpoint, identity)?
            .request
            .request
            .identity()
    );
    Ok(poisoned)
}

pub(super) fn checkpoint_with_code_cell_records(
    checkpoint: &RuntimeCheckpoint,
    turn_id: TurnId,
    operations: Vec<DurableOperationRecord>,
) -> TestResult<RuntimeCheckpoint> {
    let prior = checkpoint.manifest();
    let ledger = RuntimeOperationLedger::new(
        prior.ledger().commands().into_iter().cloned().collect(),
        operations,
    )?;
    let lifecycle = working_lifecycle(turn_id, &ledger)?;
    let old_topology = prior.topology();
    let commit_identity = checkpoint_commit_identity(CheckpointCommitFacts {
        checkpoint_id: old_topology.checkpoint_id,
        parent_checkpoint_id: old_topology
            .parent_checkpoint_id
            .ok_or("working checkpoint omitted its parent")?,
        branch_revision: old_topology.branch_revision,
        lifecycle: &lifecycle,
        history_identity: prior.canonical().history().identity(),
        ledger: &ledger,
        context_identity: prior.canonical().context().identity(),
        named_state: prior.named_state(),
        family_artifact: prior.family_artifact(),
    })?;
    Ok(RuntimeCheckpoint::new(RuntimeManifest::new(
        prior.provenance().clone(),
        RuntimeTopology {
            session_id: old_topology.session_id,
            branch_id: old_topology.branch_id,
            checkpoint_id: old_topology.checkpoint_id,
            parent_checkpoint_id: old_topology.parent_checkpoint_id,
            branch_revision: old_topology.branch_revision,
            fork: old_topology.fork,
            line: old_topology.line,
            line_generation: old_topology.line_generation,
            lease_fence: old_topology.lease_fence,
            commit_identity,
        },
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        prior.canonical().clone(),
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        prior.family_artifact().cloned(),
        prior.interpreter_observation().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?)?)
}

/// The pending terminal record the live driver committed for a root, as the
/// bytes recovery synthesizes: the consequence commit finalizes the root in
/// the commit that records it, so it is read back from the finalized record.
pub(super) fn live_pending_terminal(record: &DurableOperationRecord) -> Option<Vec<u8>> {
    if !matches!(record.kind(), DurableOperationKind::Command { .. }) {
        return None;
    }
    match record.state() {
        DurableOperationState::Completed(evidence) => {
            decode_pending_terminal_record(evidence.bytes()).map(|_| evidence.bytes().to_vec())
        }
        DurableOperationState::Finalized(evidence) => {
            let terminal = read_terminal_result_record(evidence.bytes()).ok()?;
            encode_pending_terminal_record(PendingTerminalResultRecord {
                remedy: terminal.remedy,
                version: terminal.version,
                command_id: terminal.command_id,
                turn_id: terminal.turn_id,
                operation_id: terminal.operation_id,
                outcome: terminal.outcome,
                usage: terminal.usage,
            })
            .ok()
        }
        _ => None,
    }
}
