//! Real in-process cells driven through sessions: shared fixtures for the
//! ledger-retirement suite.

use super::*;
use crate::composition::ProductJavaScriptCompositionV1;
use crate::local_composition::{
    LocalCompositionAttachment, LocalCompositionEngineArtifact, LocalCompositionProfile,
    ProductExtensionEvidence,
};
use plakous_test_support::{ModelScenario, ScriptedModel};
mod ledger_retirement;

const MARKERS: [&str; 2] = ["exec_js", "wait_js"];

fn registry(probe: Arc<dyn plakous_tools::ToolExecutor>) -> TestResult<FrozenToolRegistry> {
    let mut registry = ToolRegistryBuilder::default();
    plakous_tools::register_packs(
        &crate::tools::standard_coding_packs_in_memory()?,
        &mut registry,
    )?;
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("real-cell-crash.probe")?, ToolExecutorId::new("real-cell-crash.probe")?,
        plakous_tools::ToolExecutorBindingIdentity::new(1, &[b"real-cell-crash.probe"] )?,
        ToolDefinition::new(ToolName::new("probe")?, "1.0.0", "Record one nested call.",
            ToolInputContract::structured(serde_json::json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{},"required":[],"additionalProperties":false}))?,
            ToolOutputContract::utf8(128)?, ToolConcurrency::Parallel, ToolEffect::ReadOnly)?, probe,
    ).nested_eligible())?;
    ProductJavaScriptCompositionV1::register_markers_into(&mut registry)?;
    Ok(registry.freeze())
}

fn profile(
    registry: FrozenToolRegistry,
    target: plakous_tools::ProviderModelProjectionIdentityV2,
) -> TestResult<LocalCompositionProfile> {
    Ok(LocalCompositionProfile::cell(
        &(&ProductJavaScriptCompositionV1::compile_for_kind(
            plakous_tools::JobConfig::default(),
            registry,
            target,
            plakous_tools::CodingPresentation::Pi,
            [ToolName::new("probe")?],
        )?)
            .into(),
    )?)
}

fn binding_scenarios(
    root: &Path,
    registry: FrozenToolRegistry,
    scenarios: Vec<ModelScenario>,
    config: plakous_agent::AgentConfig,
    durability: LocalDurabilityDisposition,
) -> TestResult<(SessionRuntimeBinding, Arc<ScriptedModel>)> {
    let facts = descriptor()?;
    let authority = RuntimeModelAuthority::new(
        &facts,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"real-cell-crash"])?,
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"real-cell-crash-credential"],
        )?,
        1,
        timestamp()?,
        None,
    )?;
    let model = Arc::new(
        ScriptedModel::new(facts.clone(), scenarios)
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
    );
    let runtime = binding_model(
        root,
        registry,
        config,
        durability,
        (model.clone(), authority),
    )?;
    Ok((runtime, model))
}

fn binding_model(
    root: &Path,
    registry: FrozenToolRegistry,
    config: plakous_agent::AgentConfig,
    durability: LocalDurabilityDisposition,
    model: (Arc<dyn LanguageModel>, RuntimeModelAuthority),
) -> TestResult<SessionRuntimeBinding> {
    let (model, authority) = model;
    let facts = descriptor()?;
    let configured = crate::test_model::configured_model_for_operation(
        model.clone(),
        facts,
        authority,
        registry
            .definitions()
            .iter()
            .filter(|tool| MARKERS.contains(&tool.name().as_str()))
            .cloned(),
        durability,
        OutputBoundDisposition::Enforced(NonZeroU32::new(128).ok_or("output bound")?),
        plakous_model::ToolPresentationMode::LocalCompositionOnly,
    )?;
    let target =
        crate::construction::provider_model_projection_identity(configured.configuration())?;
    let profile = profile(registry.clone(), target)?;
    let artifact = LocalCompositionEngineArtifact::javascript_v1()?;
    let identity = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[b"real-cell-crash-evidence"],
    )?;
    let evidence = ProductExtensionEvidence::cell(
        &profile,
        &artifact,
        identity,
        identity,
        configured.configuration(),
    )?;
    let attachment = LocalCompositionAttachment::builder(profile)
        .engine_artifact(artifact)
        .coding_presentation_kind(plakous_tools::CodingPresentation::Pi)
        .product_extension_evidence(evidence)
        .build()?;
    let workspace = Arc::new(WorkspacePolicy::host(root, ".")?);
    let runtime_model: Arc<dyn LanguageModel> = model.clone();
    let plan = crate::construction::compile_local_composition_plan(
        plakous_agent::HarnessProfileId::new("test.real-cell-crash")?,
        &runtime_model,
        configured.configuration(),
        &registry,
        &workspace,
    )?;
    let builder = AgentBuilder::new(configured, registry, workspace)
        .config(config)
        .harness_plan(plan)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::default(),
        ))
        .identity_sources(
            Arc::new(FixedClock::new(timestamp()?)),
            Arc::new(SystemIdGenerator),
        );
    Ok(SessionRuntimeBinding::new(
        crate::local_composition::attach_local_composition(builder, Some(attachment))?,
    ))
}
