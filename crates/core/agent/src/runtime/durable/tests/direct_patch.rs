use super::*;

async fn direct_custom_patch_decodes_canonical_model_string_before_executor(
    projected: bool,
) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let registry = if projected {
        coding_registry()?
    } else {
        let mut builder = ToolRegistryBuilder::default();
        for pack in plakous::tools::standard_coding_packs_in_memory()? {
            for registration in pack.registrations()? {
                if registration.name().as_str() == "patch_envelope" {
                    builder.register(registration)?;
                }
            }
        }
        builder.freeze()
    };
    let descriptor = standard_image_test_descriptor()?;
    let authority = artifact_authority(&descriptor, 1)?;
    // Responses stores custom input as a JSON string in the canonical call.
    // Its model-visible patch can omit the final newline.
    let patch = "*** Begin Patch\n*** Add File: direct.txt\n+λ \"quote\" \\ slash\n*** End Patch";
    let canonical_arguments = serde_json::to_string(patch)?;
    let model = Arc::new(
        ArtifactModel::new(descriptor.clone(), authority.clone(), 0, 0xc0de_7100, false)
            .with_scripted_tool_calls([(
                0,
                if projected {
                    "apply_patch"
                } else {
                    "patch_envelope"
                },
                canonical_arguments,
            )]),
    );
    let configured = configured_test_model_for_operation_with_tools(
        model.clone(),
        descriptor.clone(),
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
        ContextAdmissionRequirement::AnyBounded,
        1,
        ReasoningEffortDisposition::Disabled,
        None,
        ToolPresentationMode::Direct,
        false,
    )?;
    let profile = HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new(if projected {
            "test.direct-custom-patch-v2"
        } else {
            "test.direct-custom-patch-v1"
        })?)
        .semantic_version(ProfileSemanticVersion::new(1, 0, 0))
        .provenance(HarnessProfileProvenance::Synthetic)
        .base_instructions("")
        .instruction_strategy(InstructionCompositionStrategy::BaseOnly)
        .tool_exposure_strategy(if projected {
            ToolExposureStrategy::None
        } else {
            ToolExposureStrategy::CanonicalAll
        })
        .reasoning_strategy(ReasoningPreferenceStrategy::Disabled)
        .continuation_strategy(ContinuationPreferenceStrategy::CanonicalReplayOnly)
        .cache_strategy(CachePreferenceStrategy::Disabled)
        .build()?;
    let plan = compile_explicit_runtime_profile(
        &profile,
        model.as_ref(),
        configured.configuration(),
        &registry,
        workspace.as_ref(),
        &plakous_tools::ExecutionBackendDescriptor::local_runner(),
        Vec::new(),
    )?;
    let mut builder = AgentBuilder::new(configured.clone(), registry.clone(), workspace);
    if projected {
        let target = projection_target_for(&configured, &descriptor)?;
        let projection = CodingPresentation::Codex.projection_map(
            plakous_tools::JobConfig::default(),
            registry,
            target,
        )?;
        let admission: Arc<dyn ProjectionCandidateAdmission> = FakeProjectionAdmission::new(true);
        builder = builder
            .tool_projection(projection)
            .projection_admission(admission);
    }
    let builder = builder
        .harness_plan(plan)
        .tool_policy(Arc::new(AlwaysAllowPolicy))
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        );
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("nonzero lease")?,
    )?;
    let agent = sessions
        .create("create:direct-custom-patch", builder)
        .await
        .map_err(|error| format!("direct agent construction failed: {}", error.message()))?;
    let mut turn = agent
        .start(CommandId::new("direct-custom-patch")?, "apply the patch")
        .await
        .map_err(|error| format!("direct turn start failed: {}", error.message()))?
        .into_turn()
        .ok_or("direct patch turn not admitted")?;
    let mut events = turn.take_events()?;
    let mut completed_patch = false;
    loop {
        let event = events.recv().await?;
        match event.kind() {
            AgentEventKind::ToolCompleted {
                identity,
                observation,
                ..
            } if identity.canonical_name().as_str() == "patch_envelope" => {
                completed_patch = observation
                    .as_ref()
                    .is_some_and(crate::ToolResultObservation::succeeded);
            }
            AgentEventKind::TurnCompleted { .. } => break,
            AgentEventKind::TurnFailed { .. } => return Err("direct patch turn failed".into()),
            _ => {}
        }
    }
    assert!(completed_patch, "canonical patch call did not succeed");
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(
        std::fs::read(directory.path().join("direct.txt"))?,
        b"\xce\xbb \"quote\" \\ slash\n"
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn v2_direct_custom_patch_decodes_canonical_model_string() -> TestResult {
    direct_custom_patch_decodes_canonical_model_string_before_executor(true).await
}

#[tokio::test]
async fn v1_direct_utf8_patch_decodes_canonical_model_string() -> TestResult {
    direct_custom_patch_decodes_canonical_model_string_before_executor(false).await
}
