use std::error::Error;

use plakous_model::{
    CachePolicy, CompiledProviderConfiguration, ConfiguredLanguageModel, ConfiguredTool,
    ContextAdmissionRequirement, CredentialSelectionId, EffectiveProviderConfiguration,
    FamilyPolicyEnvelope, LanguageModel, LocalDurabilityDisposition, ModelAdapterProfileId,
    ModelImplementationIdentity, OutputBoundDisposition, OutputPolicy, ParallelToolDisposition,
    ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderRouteSelection, ProviderSemanticEvidence, ProviderStorageDisposition,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningSummaryDisposition,
    ReplayDisposition, ResolvedProviderAuthorityBinding, ResponseStateDisposition,
    RetentionDisposition, RuntimeModelAuthority, SelectedProviderConfiguration, ToolChoice,
    ToolDefinition, ToolExecutionDisposition,
};
use plakous_model::{
    Capability, CapabilityRequirement, CapacityCertificate, CapacityRule, ContextContract,
    ContextContractError, ContextEvidenceSource, CountCertificateKind, CountObservation,
    EvidenceFreshness, MeasurementCertificate, ProtocolId, ResolvedModelDescriptor, Support,
    Timestamp,
};
use plakous_model::{Digest, DigestDomain};
use std::sync::Arc;

pub(crate) const TEST_CONTEXT_ACCOUNTING_REVISION: &str = "scripted-accounting-v1";
pub(crate) const TEST_CONTEXT_PROJECTION_REVISION: &str = "scripted-projection-v1";
pub(crate) const TEST_CONTEXT_RESERVATION_REVISION: &str = "scripted-reservation-v1";
pub(crate) const TEST_CONTEXT_COUNTER_ID: &str = "scripted-counter";
pub(crate) const TEST_CONTEXT_COUNTER_REVISION: &str = "scripted-upper-bound-v1";

pub(crate) fn context_contract(
    protocol_family: ProtocolId,
    observed_at: Timestamp,
) -> Result<ContextContract, ContextContractError> {
    context_contract_with_input_ceiling(protocol_family, observed_at, 1_000_000)
}

pub(crate) fn context_contract_with_input_ceiling(
    protocol_family: ProtocolId,
    observed_at: Timestamp,
    maximum_projected_input: u64,
) -> Result<ContextContract, ContextContractError> {
    let (account, credential) = scripted_authority_bindings()?;
    scripted_contract(
        protocol_family,
        observed_at,
        authority_class(account, credential)?,
        maximum_projected_input,
    )
}

/// Builds the caller-declared input envelope the live routes use, scoped to
/// one runtime authority class.
fn scripted_contract(
    protocol_family: ProtocolId,
    observed_at: Timestamp,
    class: Digest,
    maximum_projected_input: u64,
) -> Result<ContextContract, ContextContractError> {
    let declaration = Digest::sha256(
        DigestDomain::ModelBinding,
        1,
        &[b"plakous-facade-scripted-declaration"],
    )?;
    let freshness = EvidenceFreshness::new(observed_at, None)?;
    ContextContract::new(
        protocol_family,
        TEST_CONTEXT_ACCOUNTING_REVISION,
        TEST_CONTEXT_PROJECTION_REVISION,
        TEST_CONTEXT_RESERVATION_REVISION,
        CapacityCertificate::custom_envelope(
            "scripted-capacity",
            "scripted-capacity-v1",
            CapacityRule::ProviderReservedInput {
                reported_context_window: None,
                maximum_projected_input,
                auto_compact_input: None,
            },
            class,
            freshness,
            declaration,
            "scripted-declaration-v1",
        )?,
        vec![MeasurementCertificate::new(
            TEST_CONTEXT_COUNTER_ID,
            TEST_CONTEXT_COUNTER_REVISION,
            "scripted-complete-projection",
            "scripted-method-v1",
            ContextEvidenceSource::CallerDeclaration,
            CountCertificateKind::CustomEnvelopeUpperBound { declaration },
            Some(class),
            freshness,
        )?],
    )
}

fn authority_class(account: Digest, credential: Digest) -> Result<Digest, ContextContractError> {
    RuntimeModelAuthority::authority_class_for(account, credential).map_err(|error| {
        ContextContractError::DescriptorBinding {
            reason: error.to_string(),
        }
    })
}

/// Rebinds the scripted contract `descriptor` carries to the authority class
/// of `account` and `credential`, as a custom route binds its contract to the
/// authority it resolved. A descriptor without a contract is returned as is.
#[cfg_attr(
    not(feature = "store"),
    allow(dead_code, reason = "the session tests use it")
)]
pub(crate) fn bind_scripted_contract(
    descriptor: ResolvedModelDescriptor,
    account: Digest,
    credential: Digest,
) -> Result<ResolvedModelDescriptor, ContextContractError> {
    let Some(contract) = descriptor.context_contract() else {
        return Ok(descriptor);
    };
    let capacity = contract.capacity();
    let contract = scripted_contract(
        contract.protocol_family().clone(),
        capacity.freshness().observed_at(),
        authority_class(account, credential)?,
        capacity.rule().input_ceiling(),
    )?;
    Ok(descriptor.with_context_contract(contract))
}

pub(crate) fn with_context_contract(
    descriptor: ResolvedModelDescriptor,
    observed_at: Timestamp,
) -> Result<ResolvedModelDescriptor, ContextContractError> {
    let protocol_family = descriptor.protocol().clone();
    Ok(descriptor.with_context_contract(context_contract(protocol_family, observed_at)?))
}

#[cfg(all(feature = "codex", feature = "grok", feature = "claude"))]
pub(crate) fn with_input_ceiling_context_contract(
    descriptor: ResolvedModelDescriptor,
    observed_at: Timestamp,
    maximum_projected_input: u64,
) -> Result<ResolvedModelDescriptor, ContextContractError> {
    let protocol_family = descriptor.protocol().clone();
    Ok(
        descriptor.with_context_contract(context_contract_with_input_ceiling(
            protocol_family,
            observed_at,
            maximum_projected_input,
        )?),
    )
}

pub(crate) fn context_observation() -> Result<CountObservation, ContextContractError> {
    CountObservation::new(TEST_CONTEXT_COUNTER_ID, TEST_CONTEXT_COUNTER_REVISION, 64)
}

fn scripted_authority_bindings() -> Result<(Digest, Digest), ContextContractError> {
    Ok((
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"plakous-facade-scripted-account"],
        )?,
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"plakous-facade-scripted-credential"],
        )?,
    ))
}

pub(crate) fn runtime_authority(
    descriptor: &ResolvedModelDescriptor,
    checked_at: Timestamp,
) -> Result<RuntimeModelAuthority, Box<dyn Error>> {
    let (account, credential) = scripted_authority_bindings()?;
    Ok(RuntimeModelAuthority::new(
        descriptor, account, credential, 1, checked_at, None,
    )?)
}

pub(crate) fn scripted_model(
    descriptor: ResolvedModelDescriptor,
    scenarios: impl IntoIterator<Item = plakous_test_support::ModelScenario>,
    checked_at: Timestamp,
) -> Result<plakous_test_support::ScriptedModel, Box<dyn Error>> {
    let authority = runtime_authority(&descriptor, checked_at)?;
    Ok(
        plakous_test_support::ScriptedModel::new(descriptor, scenarios)
            .with_runtime_authority(authority)
            .with_context_observation(context_observation()?),
    )
}

#[cfg_attr(
    not(feature = "store"),
    allow(dead_code, reason = "the session tests use it")
)]
pub(crate) fn configured_model(
    model: Arc<dyn LanguageModel>,
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    tools: impl IntoIterator<Item = ToolDefinition>,
    local_durability: LocalDurabilityDisposition,
    output_bound: OutputBoundDisposition,
) -> Result<ConfiguredLanguageModel, Box<dyn Error>> {
    configured_model_for_operation(
        model,
        descriptor,
        authority,
        tools,
        local_durability,
        output_bound,
        plakous_model::ToolPresentationMode::Direct,
    )
}

#[cfg_attr(
    not(feature = "store"),
    allow(dead_code, reason = "the session tests use it")
)]
pub(crate) fn configured_compaction_model(
    model: Arc<dyn LanguageModel>,
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    local_durability: LocalDurabilityDisposition,
) -> Result<ConfiguredLanguageModel, Box<dyn Error>> {
    configured_model(
        model,
        descriptor,
        authority,
        std::iter::empty(),
        local_durability,
        OutputBoundDisposition::Enforced(
            std::num::NonZeroU32::new(128).ok_or("nonzero configured output bound")?,
        ),
    )
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the test helper mirrors the production descriptor-consuming configuration seam"
)]
#[cfg_attr(
    not(feature = "store"),
    allow(dead_code, reason = "the session tests use it")
)]
pub(crate) fn configured_model_for_operation(
    model: Arc<dyn LanguageModel>,
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    tools: impl IntoIterator<Item = ToolDefinition>,
    local_durability: LocalDurabilityDisposition,
    output_bound: OutputBoundDisposition,
    tool_mode: plakous_model::ToolPresentationMode,
) -> Result<ConfiguredLanguageModel, Box<dyn Error>> {
    let cache = if tool_mode == plakous_model::ToolPresentationMode::Direct
        && descriptor
            .capabilities()
            .get(Capability::Caching)
            .is_some_and(|fact| matches!(fact.support(), Support::Native | Support::Emulated))
    {
        CachePolicy::Enabled {
            requirement: CapabilityRequirement::Required,
        }
    } else {
        CachePolicy::Disabled
    };
    let behavior = ProviderBehaviorConfiguration {
        processing_tier: plakous_model::ProcessingTierDisposition::Standard,
        tool_mode,
        reasoning_effort: ReasoningEffortDisposition::Disabled,
        reasoning_summary: ReasoningSummaryDisposition::Omit,
        reasoning_include: ReasoningIncludeDisposition::Omit,
        replay: ReplayDisposition::Disabled,
        cache,
        tools: tools
            .into_iter()
            .map(|definition| {
                ConfiguredTool::new(
                    definition,
                    ToolExecutionDisposition::Local,
                    plakous_model::ToolCallerDisposition::DirectOnly,
                )
            })
            .collect(),
        hosted_tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        parallel_tools: ParallelToolDisposition::Disabled,
        output: OutputPolicy::default(),
        output_bound,
        storage: ProviderStorageDisposition::OmittedRouteContract,
        retention: RetentionDisposition::RouteContract {
            profile: descriptor.profile().clone(),
            revision: ProviderProfileRevisionId::new("scripted-retention-v1")?,
        },
        response_state: ResponseStateDisposition::Stateless,
        context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
        local_durability,
    };
    let selected = SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.profile().clone(),
            ProviderProfileRevisionId::new("scripted-integration-v1")?,
            ModelAdapterProfileId::new("scripted.auth")?,
            ProviderProfileRevisionId::new("scripted-auth-v1")?,
            ProviderAuthorityClassId::new("scripted-test")?,
            CredentialSelectionId::new("scripted-test-credential")?,
            descriptor.requested_model().clone(),
        ),
        behavior.clone(),
    )?;
    let stable_authority = ResolvedProviderAuthorityBinding::new(
        &descriptor,
        &authority,
        ProviderSemanticEvidence::new(1, b"scripted-test-provider-semantics-v1".to_vec())?,
    )?;
    let family_policy = FamilyPolicyEnvelope::new(
        descriptor
            .model_family()
            .cloned()
            .ok_or("scripted test descriptor requires an explicit model family")?,
        1,
        1,
        1,
        b"scripted-test-family-policy-v1".to_vec(),
    )?;
    let effective = EffectiveProviderConfiguration::compile(
        &selected,
        descriptor.clone(),
        ModelImplementationIdentity::release_owned(
            &plakous_model::StandardIntegrationAuthority::release_owned(),
            &descriptor,
            1,
        )?,
        stable_authority,
        behavior,
        family_policy,
    )?;
    ConfiguredLanguageModel::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        model,
        CompiledProviderConfiguration::new(selected, effective)?,
        authority,
    )
    .map_err(Into::into)
}
