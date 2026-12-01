//! Exact reopen of the historical paid-fold records.

use super::compaction_recovery_cases::{native_summary_segment, native_text_segment};
use super::*;

#[tokio::test]
async fn historical_harness_fold_recovers_and_rereads_its_exact_receipt() -> TestResult {
    for effort in [
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ] {
        Box::pin(historical_paid_compaction_case(false, effort)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn historical_native_fold_recovers_and_rereads_its_exact_receipt() -> TestResult {
    for effort in [
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ] {
        Box::pin(historical_paid_compaction_case(true, effort)).await?;
    }
    Ok(())
}

async fn historical_paid_compaction_case(native: bool, effort: ReasoningEffort) -> TestResult {
    use crate::runtime::compaction::instruction::CompactionInstruction;
    use crate::runtime::compaction::request::harness_compaction_input;
    use plakous_model::{ContextHistoryPlan, SemanticCompactionCut};

    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let lease = NonZeroU64::new(30).ok_or("lease")?;
    let sessions =
        DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required, lease)?;
    let now = Timestamp::new(10, 0)?;
    let descriptor = if native {
        native_compact_test_descriptor_with_facet("test.route", now)?
    } else {
        native_compact_test_descriptor("test.route", now)?
    };
    let authority = artifact_authority(&descriptor, 1)?;
    let registry = oversized_tool_registry(&[1_000, 1_000, 1_000])?;
    let turn_bound = NonZeroU32::new(64_000).ok_or("turn ceiling")?;
    let build = |model: Arc<dyn LanguageModel>| -> TestResult<AgentBuilder> {
        let configured = configured_test_model_with_output_bound(
            model,
            descriptor.clone(),
            authority.clone(),
            &registry,
            LocalDurabilityDisposition::DurableRequired,
            ContextAdmissionRequirement::AnyBounded,
            1,
            ReasoningEffortDisposition::Enabled(effort),
            None,
            ToolPresentationMode::Direct,
            true,
            turn_bound.get(),
        )?;
        Ok(
            AgentBuilder::new(configured, registry.clone(), workspace.clone())
                .request_policy(AgentRequestPolicy::new(
                    GenerationLimits::new(Some(turn_bound), Vec::new())?,
                    ReasoningPolicy::Enabled {
                        effort: Some(effort),
                        requirement: CapabilityRequirement::Required,
                    },
                ))
                .tool_policy(Arc::new(AlwaysAllowPolicy))
                .identity_sources(Arc::new(FixedClock::new(now)), Arc::new(SystemIdGenerator)),
        )
    };
    let live = Arc::new(
        ArtifactModel::new(descriptor.clone(), authority.clone(), 4, 99_000, false)
            .with_scripted_tool_calls((0..3).map(|round| (round, "probe", "{}".to_owned())))
            .with_byte_derived_context_tokens(),
    );
    let agent = sessions
        .create("create:historical-paid-fold", build(live.clone())?)
        .await?;
    let result = agent.prompt("read three pages").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.tool_calls(), 3);
    let source_checkpoint = agent.checkpoint();
    let canonical = source_checkpoint.manifest().canonical();
    let exchanges = |history: &CanonicalHistory| {
        history
            .segments()
            .iter()
            .filter(|segment| segment.kind() == HistorySegmentKind::ToolExchange)
            .map(HistorySegment::identity)
            .collect::<Vec<_>>()
    };
    let original = exchanges(canonical.history());
    assert_eq!(original.len(), 3);
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        source_checkpoint.id(),
    );
    let operation_id = "compact:historical-paid-fold";
    let identity = DurableCompactionIdentity::new(operation_id, source)?;
    store.halt_after_checkpoint(identity.dispatched_checkpoint);
    let _outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            operation_id.to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Manual,
            build(live)?.with_compaction_generation_limits()?,
        ))
        .await
        .map_err(|error| format!("{error:?}"))?;
    agent.shutdown().await?;
    store.resume_commits();
    let dispatched = store
        .load_checkpoint(identity.dispatched_checkpoint)
        .await?;
    let decoded = decode_paid_compaction_operations(dispatched.checkpoint(), identity)?;
    let mut historical = decoded.request;
    historical.target_affinity_entropy = [7; 32];
    assert_eq!(historical.version, if native { 3 } else { 2 });
    if !native {
        // Write the historical policy independently of the reader's clamp
        // and recency choice. Both are exact parts of the recorded request.
        let projection = canonical.projection();
        let cut = SemanticCompactionCut::seal(&projection, &ContextHistoryPlan::new(&projection)?)?;
        assert_ne!(
            cut.identity(),
            historical.cut,
            "the historical cut must differ"
        );
        let prefix = historical.request.stable_prefix();
        let mut legacy_prefix = StableRequestPrefix::new(
            prefix.selected_provider_configuration_id(),
            prefix.effective_provider_configuration_id(),
            prefix.processing_tier().clone(),
            prefix.instructions().to_vec(),
            prefix.tools().to_vec(),
            prefix.hosted_tools().to_vec(),
            prefix.output().clone(),
            prefix.reasoning(),
            ToolChoice::None,
            prefix.cache(),
            GenerationLimits::new(NonZeroU32::new(16_384), Vec::new())?,
            prefix.native().clone(),
            prefix.resolved_harness_plan_identity(),
        )?
        .with_context_admission_requirement(prefix.context_admission_requirement())?;
        if let Some(projection) = prefix.tool_projection() {
            legacy_prefix = legacy_prefix.with_tool_projection(projection.clone())?;
        }
        historical.request = ModelRequest::from_parts(
            legacy_prefix,
            harness_compaction_input(
                &cut,
                identity.workflow_id,
                CompactionInstruction::for_ledger(source_checkpoint.manifest().ledger()),
            )?,
            historical.request.metadata(),
        )?;
        historical.cut = cut.identity();
    } else {
        assert_eq!(
            historical.request.limits().max_output_tokens(),
            Some(turn_bound)
        );
    }
    let prepared_model = RecoveryCompactionModel::new(
        descriptor.clone(),
        authority.clone(),
        plakous_test_support::ScriptedRecoveryState::new(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let plan = descriptor.validate_request(historical.request.clone(), ValidationMode::Strict)?;
    let response = ModelResponse::new(
        if native {
            native_summary_segment(97_800)?.items().to_vec()
        } else {
            native_text_segment(
                HistorySegmentKind::Conversation,
                97_800,
                Actor::Assistant,
                "summary",
            )?
            .items()
            .to_vec()
        },
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        plan.digest(),
    );
    let prepared = prepared_model.prepare_call(
        plan,
        ModelPreparationContext::new(authority.clone(), now)
            .with_cache_affinity(canonical.context().affinity().clone()),
    )?;
    let recovery_request = prepared.record().recovery_request()?;
    // The old provider already finished; the old owner only persisted Dispatched.
    let scripted = plakous_test_support::ScriptedRecoveryState::from_snapshot(
        &serde_json::to_vec(&serde_json::json!([{
            "record": prepared.record(), "outcome": { "Completed": response }, "starts": 1,
        }]))?,
    )?;
    let records = dispatched
        .checkpoint()
        .manifest()
        .ledger()
        .operations()
        .into_iter()
        .map(|record| {
            let bytes = if record.operation_id() == decoded.compaction.0 {
                serde_json::to_vec(&historical)?
            } else if record.operation_id() == decoded.provider.0 {
                serde_json::to_vec(prepared.record())?
            } else {
                return Ok(record.clone());
            };
            Ok(DurableOperationRecord::new(
                record.operation_id(),
                record.kind().clone(),
                runtime_component(RuntimeComponentKind::Operation, bytes)?,
                record.transitions().to_vec(),
            )?)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let old = checkpoint_with_compaction_records(dispatched.checkpoint(), identity, records)?;
    let bundle = RuntimeCheckpointCodec::bundle(&old, None)?;
    let reference = CheckpointObjectRef::from_store(old.id(), bundle.root(), old.integrity());
    let stored = StoredCheckpoint::from_store(reference, bundle)?;
    {
        let mut state = lock_mutex(&store.state);
        let session = state
            .loaded
            .as_ref()
            .ok_or("missing source branch")?
            .session();
        let head = BranchHead::from_store(
            source.session(),
            BranchRevision::from_store(old.manifest().topology().branch_revision),
            reference,
        );
        state.loaded = Some(crate::LoadedBranch::from_store(
            session,
            head,
            stored.clone(),
        ));
        state.stored = Some(stored.clone());
        state.stored_commits.insert(old.id(), stored);
        state.active_lease = None;
        state.released_lease = None;
    }

    let model = RecoveryCompactionModel::new(
        descriptor.clone(),
        authority.clone(),
        scripted.clone(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let target = DurableSessionAddress::new(
        source.session_id,
        source.branch_id,
        identity.success_checkpoint,
    );
    assert_eq!(
        Box::pin(sessions.recover_compaction(
            operation_id,
            source,
            build(model.clone())?.with_compaction_generation_limits()?
        ))
        .await?,
        DurableCompactionRecoveryOutcome::Compacted { source, target },
    );
    assert_eq!(model.recover_calls.load(Ordering::Acquire), 1);
    assert_eq!(model.starts.load(Ordering::Acquire), 0);
    assert_eq!(scripted.start_count(&recovery_request), 1);
    let published = store.load_checkpoint(target.checkpoint_id).await?;
    let successor = published.checkpoint().manifest().canonical();
    assert_eq!(exchanges(successor.history()), original[2..]);
    assert_eq!(
        successor.context().affinity().epoch(),
        canonical.context().affinity().epoch() + 1
    );

    let reopened =
        DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required, lease)?;
    assert_eq!(
        reopened.compaction_receipt(operation_id, source).await?,
        DurableCompactionReceipt::Compacted { source, target },
    );
    let DurableRuntimeOpen::Opened(agent) = reopened
        .open("open:historical-paid-fold", target, build(model.clone())?)
        .await?
    else {
        return Err("historical successor did not reopen".into());
    };
    assert_eq!(agent.checkpoint().manifest().canonical(), successor);
    assert_eq!(model.starts.load(Ordering::Acquire), 0);
    agent.shutdown().await?;
    Ok(())
}
