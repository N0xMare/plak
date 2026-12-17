use crate::RuntimeComponentKind;
use crate::manifest::{
    BindingReference, DriverState, DurableCommandDisposition, DurableCommandRecord,
    DurableOperationKind, DurableOperationRecord, DurableOperationState,
    DurableOperationTransition, ModelRouteBinding, ProducerProvenance, ReconstructiveComponent,
    RecoveryAction, RecoveryHandlerSignature, RecoveryObligation, RecoveryObligationKind,
    RevalidationFact, RuntimeCanonicalState, RuntimeContextState, RuntimeDurability,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeOperationRoot, RuntimeTopology,
    RuntimeWorkingRoot, ToolBindings, WorkingRecoveryPhase,
};
use crate::{
    CompilerModelFacts, CompilerRuntimeFacts, CompilerToolFacts, FeatureSupportFact,
    HARNESS_PLAN_COMPONENT_FORMAT_VERSION, HarnessCompilerInputs, HarnessPlanComponentEnvelope,
    HarnessProfileCompiler, HarnessProfileId, HarnessProfileSpecBuilder,
};
use plakous_model::{
    Actor, BranchId, CachePolicy, CanonicalHistory, CapabilitySet, CompiledProviderConfiguration,
    ContentBlock, ContextAdmissionRequirement, ConversationItem, CredentialSelectionId,
    EffectiveProviderConfiguration, EntryId, FamilyPolicyEnvelope, GenerationLimits,
    HistorySegmentKind, LocalDurabilityDisposition, ModelAdapterProfileId, ModelFamilyId, ModelId,
    ModelImplementationIdentity, NativeOptions, OutputBoundDisposition, OutputPolicy,
    ParallelToolDisposition, ProtocolId, Provenance, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderProfileRevisionId, ProviderRouteSelection,
    ProviderSemanticEvidence, ProviderStorageDisposition, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningPolicy, ReasoningSummaryDisposition, ReplayDisposition,
    ResolvedModelDescriptor, ResolvedProviderAuthorityBinding, ResponseStateDisposition,
    RetentionDisposition, RouteId, RuntimeModelAuthority, SelectedProviderConfiguration, SessionId,
    StableRequestPrefix, TextBlock, Timestamp, ToolChoice, TurnId, WorkingProjection,
};
use plakous_model::{CheckpointId, Digest, DigestDomain, HistorySegment};
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
fn id<T>(value: u128) -> TestResult<T>
where
    T: TryFrom<Uuid>,
    T::Error: std::error::Error + 'static,
{
    Ok(T::try_from(Uuid::from_u128(value))?)
}

fn digest(domain: DigestDomain, label: &[u8]) -> TestResult<Digest> {
    Ok(Digest::sha256(domain, 1, &[label])?)
}

pub(super) fn component(
    kind: RuntimeComponentKind,
    revision: u32,
    label: &[u8],
) -> TestResult<ReconstructiveComponent> {
    Ok(ReconstructiveComponent::new(
        kind,
        revision,
        label.to_vec(),
    )?)
}

pub(crate) fn history_segment(index: usize) -> TestResult<HistorySegment> {
    let item = ConversationItem::new(
        id::<EntryId>(10_000_u128.saturating_add(index as u128))?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(
            format!("persistent turn {index}"),
            None,
        )?)],
        Provenance::UserInput,
    )?;
    Ok(HistorySegment::new(
        HistorySegmentKind::Conversation,
        vec![item],
    )?)
}

fn provider_configuration() -> TestResult<CompiledProviderConfiguration> {
    let descriptor = ResolvedModelDescriptor::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        ProtocolId::new("test.protocol")?,
        RouteId::new("test.route")?,
        ModelId::new("test-model")?,
        None,
        Some(ModelFamilyId::new("bundle-family")?),
        ModelAdapterProfileId::new("test.adapter")?,
        CapabilitySet::default(),
    );
    let behavior = ProviderBehaviorConfiguration {
        processing_tier: plakous_model::ProcessingTierDisposition::Standard,
        tool_mode: plakous_model::ToolPresentationMode::Direct,
        reasoning_effort: ReasoningEffortDisposition::Disabled,
        reasoning_summary: ReasoningSummaryDisposition::Omit,
        reasoning_include: ReasoningIncludeDisposition::Omit,
        replay: ReplayDisposition::Disabled,
        cache: CachePolicy::Disabled,
        tools: Vec::new(),
        hosted_tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        parallel_tools: ParallelToolDisposition::Disabled,
        output: OutputPolicy::default(),
        output_bound: OutputBoundDisposition::NoRequestBound,
        storage: ProviderStorageDisposition::OmittedRouteContract,
        retention: RetentionDisposition::RouteContract {
            profile: descriptor.profile().clone(),
            revision: ProviderProfileRevisionId::new("bundle-retention-v1")?,
        },
        response_state: ResponseStateDisposition::Stateless,
        context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
        local_durability: LocalDurabilityDisposition::DurableRequired,
    };
    let selected = SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.profile().clone(),
            ProviderProfileRevisionId::new("bundle-integration-v1")?,
            ModelAdapterProfileId::new("bundle.auth")?,
            ProviderProfileRevisionId::new("bundle-auth-v1")?,
            ProviderAuthorityClassId::new("bundle-test")?,
            CredentialSelectionId::new("bundle-test-credential")?,
            descriptor.requested_model().clone(),
        ),
        behavior.clone(),
    )?;
    let family_policy = FamilyPolicyEnvelope::new(
        descriptor.model_family().cloned().ok_or("model family")?,
        1,
        1,
        1,
        b"bundle-family-policy-v1".to_vec(),
    )?;
    let authority = RuntimeModelAuthority::new(
        &descriptor,
        digest(DigestDomain::ModelBinding, b"bundle-account")?,
        digest(DigestDomain::ModelBinding, b"bundle-credential-authority")?,
        1,
        Timestamp::new(10, 0)?,
        Some(Timestamp::new(20, 0)?),
    )?;
    let stable_authority = ResolvedProviderAuthorityBinding::new(
        &descriptor,
        &authority,
        ProviderSemanticEvidence::new(1, b"bundle-provider-semantics-v1".to_vec())?,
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
    Ok(CompiledProviderConfiguration::new(selected, effective)?)
}

fn plan_component(
    configuration: &CompiledProviderConfiguration,
) -> TestResult<(ReconstructiveComponent, Digest)> {
    let spec = HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new("runtime.bundle.fixture")?)
        .base_instructions("exact runtime bundle fixture")
        .build()?;
    let descriptor = configuration.effective().descriptor();
    let model = CompilerModelFacts::new(
        configuration.selected_identity(),
        configuration.effective_identity(),
        descriptor.protocol().clone(),
        descriptor.route().clone(),
        descriptor.requested_model().clone(),
        descriptor.profile().clone(),
        descriptor.semantic_binding_digest()?,
        FeatureSupportFact::Unsupported,
        FeatureSupportFact::Unsupported,
        FeatureSupportFact::Unsupported,
    );
    let tools = CompilerToolFacts::new(
        digest(DigestDomain::ToolDefinition, b"bundle-tools")?,
        Vec::new(),
    )?;
    let runtime = CompilerRuntimeFacts::new(
        digest(DigestDomain::ExecutionEnvironment, b"bundle-environment")?,
        crate::MAX_INSTRUCTION_BYTES,
        false,
        false,
        false,
    );
    let inputs = HarnessCompilerInputs::new(model, tools, runtime, Vec::new())?;
    let plan = HarnessProfileCompiler::new().compile(&spec, &inputs)?;
    let identity = *plan.plan_digest();
    let bytes = HarnessPlanComponentEnvelope::capture(
        &spec,
        &inputs,
        &plan,
        crate::RUNTIME_POLICY_REVISION,
    )?
    .encode()?;
    Ok((
        ReconstructiveComponent::new(
            RuntimeComponentKind::HarnessPlan,
            HARNESS_PLAN_COMPONENT_FORMAT_VERSION,
            bytes,
        )?,
        identity,
    ))
}

pub(crate) fn fixture_with_history(
    history: CanonicalHistory,
    checkpoint_number: u128,
    working: bool,
) -> TestResult<DriverState> {
    fixture_with_history_and_ledger(history, checkpoint_number, working, None, None)
}

pub(crate) fn fixture_with_history_and_ledger(
    history: CanonicalHistory,
    checkpoint_number: u128,
    working: bool,
    supplied_ledger: Option<RuntimeOperationLedger>,
    supplied_lifecycle: Option<RuntimeLifecycle>,
) -> TestResult<DriverState> {
    fixture_with_context(
        history,
        checkpoint_number,
        working,
        supplied_ledger,
        supplied_lifecycle,
        RuntimeContextState::genesis(id(1)?, id(2)?, [0x4b; 32])?,
        FixtureState::default(),
    )
}

struct FixtureState {
    named: crate::manifest::NamedState,
    tool_environment: &'static [u8],
}

impl Default for FixtureState {
    fn default() -> Self {
        Self {
            named: crate::manifest::NamedState::default(),
            tool_environment: b"environment-v1",
        }
    }
}

fn fixture_with_context(
    history: CanonicalHistory,
    checkpoint_number: u128,
    working: bool,
    supplied_ledger: Option<RuntimeOperationLedger>,
    supplied_lifecycle: Option<RuntimeLifecycle>,
    context: RuntimeContextState,
    state: FixtureState,
) -> TestResult<DriverState> {
    let provider_configuration = provider_configuration()?;
    let descriptor = provider_configuration.effective().descriptor();
    let (harness_plan, plan_identity) = plan_component(&provider_configuration)?;
    let prefix = StableRequestPrefix::new(
        provider_configuration.selected_identity(),
        provider_configuration.effective_identity(),
        provider_configuration
            .effective()
            .behavior()
            .processing_tier
            .clone(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        OutputPolicy::default(),
        ReasoningPolicy::Disabled,
        ToolChoice::default(),
        CachePolicy::Disabled,
        GenerationLimits::default(),
        NativeOptions::default(),
        Some(plan_identity),
    )?;
    let canonical =
        RuntimeCanonicalState::new(prefix, history, WorkingProjection::default(), context)?;
    let account = BindingReference::new("account-authority", "account-ref", 1)?;
    let profile = BindingReference::new("profile-authority", "profile-ref", 1)?;
    let admission = RevalidationFact::new(
        account.clone(),
        Timestamp::new(10, 0)?,
        Some(Timestamp::new(20, 0)?),
        component(RuntimeComponentKind::AdmissionEvidence, 1, b"admission-v1")?,
    )?;
    let binding = ModelRouteBinding::new(
        descriptor.protocol().clone(),
        descriptor.route().clone(),
        descriptor.requested_model().clone(),
        descriptor.reported_model().cloned(),
        descriptor.model_family().cloned(),
        descriptor.profile().clone(),
        account,
        profile,
        descriptor.semantic_binding_digest()?,
        component(RuntimeComponentKind::ModelDescriptor, 1, b"descriptor-v1")?,
        admission,
    )?;
    let tools = ToolBindings::new(
        component(
            RuntimeComponentKind::ToolRegistry,
            plakous_tools::TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION,
            b"registry-v1",
        )?,
        component(
            RuntimeComponentKind::ToolExposure,
            plakous_tools::TOOL_EXPOSURE_DESCRIPTOR_V2_CODEC_REVISION,
            b"exposure-v1",
        )?,
        component(
            RuntimeComponentKind::ExecutionEnvironment,
            1,
            state.tool_environment,
        )?,
        component(RuntimeComponentKind::EffectPolicy, 1, b"effect-policy-v1")?,
        BindingReference::new("policy-authority", "policy-ref", 1)?,
    )?;
    let turn_id = id::<TurnId>(7_001)?;
    let operation = DurableOperationRecord::new(
        1,
        DurableOperationKind::Provider {
            root: RuntimeOperationRoot::Turn(turn_id),
            attempt_id: id(7_002)?,
        },
        component(RuntimeComponentKind::Operation, 1, b"provider-request")?,
        if working {
            vec![DurableOperationTransition::new(
                id(7_003)?,
                DurableOperationState::Prepared,
            )]
        } else {
            vec![
                DurableOperationTransition::new(id(7_003)?, DurableOperationState::Prepared),
                DurableOperationTransition::new(
                    id(7_007)?,
                    DurableOperationState::LocatorBound(component(
                        RuntimeComponentKind::Operation,
                        1,
                        b"provider-locator",
                    )?),
                ),
                DurableOperationTransition::new(id(7_004)?, DurableOperationState::Dispatched),
                DurableOperationTransition::new(
                    id(7_005)?,
                    DurableOperationState::Completed(component(
                        RuntimeComponentKind::Operation,
                        1,
                        b"provider-outcome",
                    )?),
                ),
                DurableOperationTransition::new(
                    id(7_006)?,
                    DurableOperationState::Finalized(component(
                        RuntimeComponentKind::Operation,
                        1,
                        b"provider-outcome",
                    )?),
                ),
            ]
        },
    )?;
    let command = DurableCommandRecord::new(
        "command-1",
        1,
        Some(turn_id),
        digest(DigestDomain::Blob, b"command-binding")?,
        component(RuntimeComponentKind::Command, 1, b"command-input")?,
        DurableCommandDisposition::Accepted,
        None,
    )?;
    let ledger = match supplied_ledger {
        Some(ledger) => ledger,
        None => RuntimeOperationLedger::new(vec![command], vec![operation])?,
    };
    let lifecycle = if let Some(lifecycle) = supplied_lifecycle {
        lifecycle
    } else if working {
        let signature = RecoveryHandlerSignature::new(
            RecoveryObligationKind::ProviderAttempt,
            RecoveryAction::ProviderEvidenceRequired,
        );
        RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::Turn {
                turn_id,
                next_round: 1,
            },
            recovery_phase: WorkingRecoveryPhase::DispatchEvidence,
            obligations: vec![RecoveryObligation::new(1, signature)],
        }
    } else {
        RuntimeLifecycle::Quiescent
    };
    let checkpoint_id = id::<CheckpointId>(20_000_u128.saturating_add(checkpoint_number))?;
    let manifest = DriverState::new(
        ProducerProvenance::new("plakous", "row-tests", "offline")?,
        RuntimeTopology {
            session_id: id::<SessionId>(1)?,
            branch_id: id::<BranchId>(2)?,
            checkpoint_id,
            parent_checkpoint_id: (checkpoint_number > 0)
                .then(|| id::<CheckpointId>(19_999_u128.saturating_add(checkpoint_number)))
                .transpose()?,
            branch_revision: u64::try_from(checkpoint_number)?,
            fork: None,
            line: plakous_model::LineId::started_by(id::<BranchId>(2)?),
            line_generation: 1,
        },
        lifecycle,
        harness_plan,
        provider_configuration,
        canonical,
        binding,
        tools,
        ledger,
        None,
        None,
        crate::manifest::JobLedger::default(),
        state.named,
        RuntimeDurability::Required,
    )?;
    Ok(manifest)
}
