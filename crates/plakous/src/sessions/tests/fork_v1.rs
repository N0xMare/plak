use super::*;
use plakous_agent::{HarnessProfileId, HarnessProfileSpecBuilder, ToolExposureOverride};
use plakous_tools::{ToolExposure, ToolExposureMap};

#[tokio::test]
async fn recompiling_fork_keeps_v1_alias_and_description_with_a_new_plan() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = SqliteSessionStore::in_memory_with_clock(
        MemoryStoreLimits::default(),
        Arc::new(FixedLeaseClock::new(timestamp()?)),
    )?;
    let sessions = AgentSessions::new(SessionBackend::from_store(
        Arc::new(store),
        RuntimeDurability::Disabled,
    ))?;
    let registry = one_tool_registry()?;
    let alias = "old_probe";
    let description = "The old probe description.";
    let identity = registry
        .identity(&ToolName::new("probe")?)
        .ok_or("fixture probe must be registered")?
        .clone();
    let exposure = ToolExposureMap::new(
        registry.clone(),
        [ToolExposure::new(identity, alias.to_owned())?
            .with_description_override(Some(description.to_owned()))?],
    )?;
    let descriptor = descriptor()?;
    let authority = RuntimeModelAuthority::new(
        &descriptor,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"account-alpha"])?,
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"credential", b"account-alpha"],
        )?,
        1,
        timestamp()?,
        None,
    )?;
    let model: Arc<dyn LanguageModel> = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?),
    );
    let configured = crate::test_model::configured_model(
        Arc::clone(&model),
        descriptor,
        authority,
        exposure.definitions().iter().cloned(),
        LocalDurabilityDisposition::Ephemeral,
        OutputBoundDisposition::Enforced(NonZeroU32::new(128).ok_or("nonzero output bound")?),
    )?;
    let profile = |instructions: &'static str| {
        HarnessProfileSpecBuilder::new()
            .id(HarnessProfileId::new("test.legacy-fork")?)
            .base_instructions(instructions)
            .cache_strategy(plakous_agent::CachePreferenceStrategy::PreferStablePrefix)
            .build()
    };
    let binding = |registry, spec| -> TestResult<SessionRuntimeBinding> {
        let plan = plakous_agent::compile_explicit_runtime_profile(
            &spec,
            model.as_ref(),
            configured.configuration(),
            &registry,
            &workspace,
            &plakous_tools::ExecutionBackendDescriptor::local_runner(),
            Vec::new(),
        )?;
        Ok(SessionRuntimeBinding::new(
            AgentBuilder::new(configured.clone(), registry, Arc::clone(&workspace))
                .harness_plan(plan)
                .request_policy(AgentRequestPolicy::new(
                    GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
                    ReasoningPolicy::default(),
                ))
                .identity_sources(
                    Arc::new(FixedClock::new(timestamp()?)),
                    Arc::new(SystemIdGenerator),
                ),
        ))
    };
    let source_profile = HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new("test.legacy-fork")?)
        .base_instructions("Before the fork")
        .cache_strategy(plakous_agent::CachePreferenceStrategy::PreferStablePrefix)
        .tool_overrides(vec![ToolExposureOverride::new(
            "probe",
            alias,
            Some(description.to_owned()),
        )?])
        .build()?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:legacy-fork")?,
            binding(registry.clone(), source_profile)?,
        ))
        .await?;
    let source = session.release().await?;
    let saved = sessions.created_tool_presentation(source).await?;
    let legacy = saved.legacy_tool_plan().expect("V1 exposure");
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::recompiling(
            SessionOperationId::new("fork:legacy-exposure")?,
            source,
            binding(
                saved.restore_registry(&registry)?,
                profile("After the fork")?.with_recorded_tool_exposure(legacy),
            )?,
        ))
        .await?
    else {
        panic!("V1 source must fork");
    };
    let before = sessions.load_exact(source, "test").await?.checkpoint;
    let after = sessions.load_exact(target, "test").await?.checkpoint;
    assert_eq!(
        before.manifest().tools().exposure(),
        after.manifest().tools().exposure()
    );
    assert_eq!(
        before.manifest().provider_configuration(),
        after.manifest().provider_configuration()
    );
    assert_ne!(
        before.manifest().harness_plan_component(),
        after.manifest().harness_plan_component()
    );
    Ok(())
}
