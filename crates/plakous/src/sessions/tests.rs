#[cfg(all(feature = "codex", feature = "grok", feature = "claude"))]
mod carry_replay;

#[path = "tests/command_ancestry.rs"]
mod command_ancestry;
mod compaction_fallback;

use plakous_agent::internal as store_api;
use plakous_agent::internal::rows::{
    AttemptPhase, AttemptPhaseRow, Commit, Committed, FeedRows, ForkSession, Frame, FrameKind,
    Head, ItemsRead, NewSession, OpenedRows, ProviderStateRow, ProviderStateWrite, PruneReceipt,
    PruneSession, RowDelta, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    DriverState, RuntimeContextTransition, RuntimeContextTransitionKind, RuntimeDurability,
    RuntimeLifecycle, SessionStoreError, StoreFuture, WorkingRecoveryPhase,
};
mod probe;
use probe::{Cut, Probe, forward_rows};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{
    fs::{File, OpenOptions},
    io::Write,
};

use super::*;

#[test]
fn export_requires_terminal_process_evidence() {
    assert!(require_export_job_terminals(false).is_ok());
    let error = require_export_job_terminals(true).expect_err("unsettled process export refusal");
    assert_ne!(error.kind(), AgentSessionsErrorKind::InvalidInput);
    assert_eq!(
        error.to_string(),
        "background process outcomes are not settled; resume the session and send a prompt to deliver their notices before exporting"
    );
}
use crate::sessions::store::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::{AgentRequestPolicy, TurnResultOutcome};
use plakous_model::{
    Actor, Capability, CapabilityConstraints, CapabilitySet, ContentBlock, ContextStatusKind,
    ConversationItem, DigestDomain, EntryId, FactProvenance, FactSource, FeatureSupport,
    FinishDetails, FinishReason, FixedClock, GenerationLimits, LanguageModel,
    LocalDurabilityDisposition, ModelAdapterProfileId, ModelError, ModelErrorKind, ModelFamilyId,
    ModelPreparationContext, ModelPreparationError, ModelPreparationErrorKind, ModelResponse,
    OutputBoundDisposition, PreparedCallRecord, PreparedModelCall, Provenance, ProviderState,
    ProviderStateKind, ReasoningPolicy, ResolvedModelDescriptor, RuntimeModelAuthority,
    RuntimeModelAuthorityOperation, Support, SystemIdGenerator, TextBlock, Timestamp,
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    TurnId, ValidatedRequestPlan,
};
use plakous_model::{
    CountObservation, HistorySegmentKind, ModelCallRecoveryOperation, ModelCallRecoveryRequest,
    ModelEvent, ModelOperationRoot, ResponseStarted, Usage,
};
use plakous_tools::{
    AlwaysAllowPolicy, FrozenToolRegistry, RegisteredToolId, ToolExecutorId, ToolOutcome,
    ToolPolicy, ToolPolicyDecision, ToolPolicyFuture, ToolPolicyRequest, ToolPolicyRevision,
    ToolRegistration, ToolRegistryBuilder, WorkspacePolicy,
};

mod fork_v1;

mod capacity;
mod debt;
mod feed;
mod lines;
mod long_turn_retention;
mod retention;

#[test]
fn facade_open_admits_only_runtime_restorable_working_phases() {
    assert!(runtime_can_restore_phase(
        SessionRecoveryPhase::EffectDecision
    ));
    assert!(runtime_can_restore_phase(
        SessionRecoveryPhase::HostedContinuation
    ));
    for phase in [
        SessionRecoveryPhase::DispatchEvidence,
        SessionRecoveryPhase::EffectReconciliation,
        SessionRecoveryPhase::Finalization,
    ] {
        assert!(!runtime_can_restore_phase(phase));
    }
}
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn test_lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct CustomRestorablePolicy;

impl ToolPolicy for CustomRestorablePolicy {
    fn revision(&self) -> ToolPolicyRevision {
        ToolPolicyRevision::new("test.custom-restorable", 7).expect("static custom policy revision")
    }

    fn evaluate(&self, _request: ToolPolicyRequest) -> ToolPolicyFuture {
        Box::pin(async { Ok(ToolPolicyDecision::Allowed) })
    }
}

fn timestamp() -> TestResult<Timestamp> {
    Ok(Timestamp::new(1, 0)?)
}

fn descriptor_for(route: &str, model: &str) -> TestResult<ResolvedModelDescriptor> {
    descriptor_for_adapter(route, model, "test.adapter")
}

fn descriptor_for_adapter(
    route: &str,
    model: &str,
    adapter: &str,
) -> TestResult<ResolvedModelDescriptor> {
    descriptor_for_adapter_at(route, model, adapter, timestamp()?)
}

fn descriptor_for_adapter_at(
    route: &str,
    model: &str,
    adapter: &str,
    observed: Timestamp,
) -> TestResult<ResolvedModelDescriptor> {
    Ok(crate::test_model::with_context_contract(
        descriptor_without_context_contract_for_adapter_at(route, model, adapter, observed)?,
        observed,
    )?)
}

fn descriptor_without_context_contract(
    route: &str,
    model: &str,
) -> TestResult<ResolvedModelDescriptor> {
    descriptor_without_context_contract_for_adapter(route, model, "test.adapter")
}

fn descriptor_without_context_contract_for_adapter(
    route: &str,
    model: &str,
    adapter: &str,
) -> TestResult<ResolvedModelDescriptor> {
    descriptor_without_context_contract_for_adapter_at(route, model, adapter, timestamp()?)
}

fn descriptor_without_context_contract_for_adapter_at(
    route: &str,
    model: &str,
    adapter: &str,
    observed: Timestamp,
) -> TestResult<ResolvedModelDescriptor> {
    let provenance = FactProvenance::new(FactSource::TestFixture, observed, None);
    let features = BTreeMap::from([
        (
            Capability::Streaming,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::default(),
                provenance,
            ),
        ),
        (
            Capability::Caching,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::default(),
                provenance,
            ),
        ),
        (
            Capability::Tools,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::default(),
                provenance,
            ),
        ),
    ]);
    Ok(ResolvedModelDescriptor::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        ProtocolId::new("test.protocol")?,
        RouteId::new(route)?,
        ModelId::new(model)?,
        None,
        Some(ModelFamilyId::new("test.family")?),
        ModelAdapterProfileId::new(adapter)?,
        CapabilitySet::new(features, BTreeMap::new()),
    ))
}

fn descriptor() -> TestResult<ResolvedModelDescriptor> {
    descriptor_for("test.route", "test.model")
}

fn runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<SessionRuntimeBinding> {
    Ok(runtime_binding_with_model_and_durability(
        workspace,
        descriptor,
        account,
        LocalDurabilityDisposition::Ephemeral,
    )?
    .0)
}

fn custom_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<SessionRuntimeBinding> {
    let binding = runtime_binding_for(workspace, descriptor, account)?;
    Ok(SessionRuntimeBinding::new(
        binding
            .builder
            .tool_policy(Arc::new(CustomRestorablePolicy)),
    ))
}

fn compaction_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<SessionRuntimeBinding> {
    let authority = scripted_authority(&descriptor, account)?;
    let model: Arc<dyn LanguageModel> = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_content_sensitive_observation(),
    );
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_compaction_model(
        model,
        descriptor,
        authority,
        local_durability,
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok(SessionRuntimeBinding::new(builder))
}

fn memory_store() -> TestResult<Arc<SqliteRowStore>> {
    Ok(Arc::new(SqliteRowStore::in_memory(
        MemoryStoreLimits::default(),
    )?))
}

fn sessions_over<S: RowStore>(
    store: &Arc<S>,
    durability: RuntimeDurability,
) -> TestResult<AgentSessions> {
    Ok(AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        durability,
    ))?)
}

/// Asserts `store` still holds `before` at the head of `locator`'s branch.
async fn assert_branch_unchanged(
    store: &SqliteRowStore,
    locator: SessionLocator,
    before: &OpenedRows,
) -> TestResult {
    let after = store.open(locator.session_id()).await?;
    assert_eq!(&after, before);
    Ok(())
}

/// The model authority a scripted test model holds for `account`.
fn scripted_authority(
    descriptor: &ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<RuntimeModelAuthority> {
    Ok(RuntimeModelAuthority::new(
        descriptor,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[account])?,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"credential", account])?,
        1,
        timestamp()?,
        None,
    )?)
}

/// An agent builder with the session tests' request policy and fixed clock.
fn session_builder(
    configured: plakous_model::ConfiguredLanguageModel,
    registry: FrozenToolRegistry,
    workspace: Arc<WorkspacePolicy>,
) -> TestResult<AgentBuilder> {
    Ok(AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::default(),
        ))
        .identity_sources(
            Arc::new(FixedClock::new(timestamp()?)),
            Arc::new(SystemIdGenerator),
        ))
}

fn durable_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<SessionRuntimeBinding> {
    Ok(runtime_binding_with_model_and_durability(
        workspace,
        descriptor,
        account,
        LocalDurabilityDisposition::DurableRequired,
    )?
    .0)
}

fn runtime_binding_with_model(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<plakous_test_support::ScriptedModel>,
)> {
    runtime_binding_with_model_and_durability(
        workspace,
        descriptor,
        account,
        LocalDurabilityDisposition::Ephemeral,
    )
}

#[test]
fn isolated_tool_scheduler_uses_private_budget() -> TestResult<()> {
    use plakous_agent::internal::ToolScheduler;

    let shared = ToolScheduler::new(64)?;
    let isolated = ToolScheduler::new(64)?;
    assert!(
        !shared.shares_budget_with(&isolated),
        "concurrent agents can have independent tool scheduler budgets"
    );
    let directory = TempDir::new()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (binding, _) = runtime_binding_with_model(workspace, descriptor()?, b"isolated-agent")?;
    isolated_tool_scheduler(binding.builder).expect("isolated scheduler install");
    Ok(())
}

/// A scripted model's session binding over `registry`. `wrap` decorates the
/// model the agent calls; the bare scripted model is returned for scripting.
fn scripted_binding(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    registry: FrozenToolRegistry,
    local_durability: LocalDurabilityDisposition,
    wrap: impl FnOnce(Arc<dyn LanguageModel>) -> Arc<dyn LanguageModel>,
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<plakous_test_support::ScriptedModel>,
)> {
    let authority = scripted_authority(&descriptor, account)?;
    let model = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?),
    );
    let configured = crate::test_model::configured_model(
        wrap(Arc::clone(&model) as _),
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        local_durability,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok((SessionRuntimeBinding::new(builder), model))
}

fn runtime_binding_with_model_and_durability(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<plakous_test_support::ScriptedModel>,
)> {
    scripted_binding(
        workspace,
        descriptor,
        account,
        ToolRegistryBuilder::default().freeze(),
        local_durability,
        |model| model,
    )
}

#[cfg(all(feature = "codex", feature = "grok", feature = "claude"))]
fn runtime_binding_with_turn_scoped_model(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<plakous_test_support::ScriptedModel>,
)> {
    scripted_binding(
        workspace,
        descriptor,
        account,
        ToolRegistryBuilder::default().freeze(),
        LocalDurabilityDisposition::Ephemeral,
        crate::subscriptions::wrap_turn_scoped_native_model,
    )
}

fn runtime_binding_with_registry(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    registry: FrozenToolRegistry,
) -> TestResult<SessionRuntimeBinding> {
    Ok(scripted_binding(
        workspace,
        descriptor,
        account,
        registry,
        LocalDurabilityDisposition::Ephemeral,
        |model| model,
    )?
    .0)
}

struct HostedPauseModel {
    scripted: Arc<plakous_test_support::ScriptedModel>,
    calls: AtomicUsize,
}

fn hosted_pause_fixture_error() -> ModelError {
    ModelError::new(
        ModelErrorKind::InvalidEvent,
        "hosted pause fixture produced invalid semantic state",
    )
}

fn prepare_completion(
    scripted: Arc<plakous_test_support::ScriptedModel>,
    plan: ValidatedRequestPlan,
    context: ModelPreparationContext,
) -> Result<PreparedModelCall, ModelPreparationError> {
    let inert = scripted.prepare_call(plan.clone(), context)?;
    let record = inert.record().clone();
    let mut output_identity = [0_u8; 16];
    output_identity.copy_from_slice(&plan.digest().bytes()[..16]);
    let output = ConversationItem::new(
        EntryId::try_from(Uuid::from_bytes(output_identity)).map_err(|_| {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                "completion fixture entry identity is invalid",
            )
        })?,
        Actor::Assistant,
        vec![ContentBlock::Text(
            TextBlock::new("completed", None).map_err(|_| {
                ModelPreparationError::rejected(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    "completion fixture text is invalid",
                )
            })?,
        )],
        Provenance::ModelOutput,
    )
    .map_err(|_| {
        ModelPreparationError::rejected(
            ModelPreparationErrorKind::InvalidConfiguration,
            "completion fixture output is invalid",
        )
    })?;
    Ok(PreparedModelCall::new(record, move |_| {
        Box::pin(async move {
            let response = ModelResponse::new(
                vec![output],
                FinishDetails::new(FinishReason::Stop, None),
                None,
                None,
                plan.digest(),
            );
            Ok(plakous_test_support::single_block_stream(response))
        })
    }))
}

impl LanguageModel for HostedPauseModel {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        self.scripted
            .clone()
            .revalidate_runtime_authority(checked_at)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        self.scripted
            .clone()
            .prepare_with_start(plan, context, move |_, plan| {
                Box::pin(async move {
                    let call = self.calls.fetch_add(1, Ordering::AcqRel);
                    let entry_id = EntryId::try_from(Uuid::from_u128(10_000_u128.saturating_add(
                        u128::try_from(call).map_err(|_| hosted_pause_fixture_error())?,
                    )))
                    .map_err(|_| hosted_pause_fixture_error())?;
                    let output = ConversationItem::new(
                        entry_id,
                        Actor::Assistant,
                        vec![ContentBlock::Text(
                            TextBlock::new(format!("hosted pause response {call}"), None)
                                .map_err(|_| hosted_pause_fixture_error())?,
                        )],
                        Provenance::ModelOutput,
                    )
                    .map_err(|_| hosted_pause_fixture_error())?;
                    let mut response = ModelResponse::new(
                        vec![output.clone()],
                        FinishDetails::new(
                            if call == 0 {
                                FinishReason::ProviderContinuation
                            } else {
                                FinishReason::Stop
                            },
                            None,
                        ),
                        None,
                        None,
                        plan.digest(),
                    );
                    if call == 0 {
                        let state = ProviderStateKind::new("responses")
                            .and_then(|kind| {
                                ProviderState::new(kind, 1, b"hosted-pause".as_slice())
                            })
                            .map_err(|_| hosted_pause_fixture_error())?;
                        response = response.with_provider_state(state);
                    }
                    Ok(plakous_test_support::single_block_stream(response))
                })
            })
    }
}

fn completing_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<SessionRuntimeBinding> {
    completing_runtime_binding_with_durability(
        workspace,
        descriptor,
        account,
        LocalDurabilityDisposition::Ephemeral,
    )
}

fn durable_completing_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
) -> TestResult<SessionRuntimeBinding> {
    completing_runtime_binding_with_durability(
        workspace,
        descriptor,
        account,
        LocalDurabilityDisposition::DurableRequired,
    )
}

fn completing_runtime_binding_with_durability(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<SessionRuntimeBinding> {
    Ok(completing_runtime_binding_with_capture_and_durability(
        workspace,
        descriptor,
        account,
        local_durability,
    )?
    .0)
}

fn completing_runtime_binding_with_capture_and_durability(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<(
    SessionRuntimeBinding,
    Arc<Mutex<Option<PreparedCallRecord>>>,
)> {
    let authority = scripted_authority(&descriptor, account)?;
    let scripted = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
    );
    let prepared = Arc::new(Mutex::new(None));
    let model: Arc<dyn LanguageModel> = {
        let prepared = Arc::clone(&prepared);
        Arc::new(scripted.with_preparer(move |scripted, plan, context| {
            let call = prepare_completion(scripted, plan, context)?;
            *test_lock(&prepared) = Some(call.record().clone());
            Ok(call)
        }))
    };
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_model(
        model,
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        local_durability,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok((SessionRuntimeBinding::new(builder), prepared))
}

/// A completing runtime whose explicit plan enrolls one instruction source —
/// an `AGENTS.md` stand-in — whose exact content is `instructions`.
fn instructed_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    instructions: &str,
) -> TestResult<SessionRuntimeBinding> {
    let authority = scripted_authority(&descriptor, account)?;
    let scripted = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
    );
    let model: Arc<dyn LanguageModel> = Arc::new(scripted.with_preparer(prepare_completion));
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_model(
        Arc::clone(&model),
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        LocalDurabilityDisposition::Ephemeral,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    let mut catalog = plakous_agent::ContextSourceCatalog::new();
    catalog.insert(plakous_agent::RegisteredContextSource::new(
        "test.agents.v1",
        instructions,
        "observed",
        "test-agents",
    )?)?;
    let selector = plakous_agent::ContextSourceSelector::new("test.agents.v1")?;
    let facts = plakous_agent::ContextSourceResolver::new(catalog)
        .resolve(std::slice::from_ref(&selector))?;
    let spec = plakous_agent::HarnessProfileSpecBuilder::new()
        .id(plakous_agent::HarnessProfileId::new("test.instructed")?)
        .base_instructions("base")
        .instruction_strategy(plakous_agent::InstructionCompositionStrategy::BaseThenSources)
        .instruction_sources(vec![selector])
        .cache_strategy(plakous_agent::CachePreferenceStrategy::PreferStablePrefix)
        .build()?;
    let plan = plakous_agent::compile_explicit_runtime_profile(
        &spec,
        model.as_ref(),
        configured.configuration(),
        &registry,
        &workspace,
        &plakous_tools::ExecutionBackendDescriptor::local_runner(),
        facts,
    )?;
    let builder = AgentBuilder::new(configured, registry, workspace)
        .harness_plan(plan)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::default(),
        ))
        .identity_sources(
            Arc::new(FixedClock::new(timestamp()?)),
            Arc::new(SystemIdGenerator),
        );
    Ok(SessionRuntimeBinding::new(builder))
}

fn hosted_pause_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    model: Arc<HostedPauseModel>,
) -> TestResult<SessionRuntimeBinding> {
    let authority = scripted_authority(&descriptor, account)?;
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_model(
        model,
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        LocalDurabilityDisposition::Ephemeral,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    Ok(SessionRuntimeBinding::new(session_builder(
        configured, registry, workspace,
    )?))
}

fn completing_compaction_runtime_binding_for(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<SessionRuntimeBinding> {
    let authority = scripted_authority(&descriptor, account)?;
    let scripted = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?)
            .with_content_sensitive_observation()
            .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
    );
    let model: Arc<dyn LanguageModel> = Arc::new(scripted.with_preparer(prepare_completion));
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_compaction_model(
        model,
        descriptor,
        authority,
        local_durability,
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok(SessionRuntimeBinding::new(builder))
}

fn runtime_binding() -> TestResult<(TempDir, SessionRuntimeBinding)> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let runtime = runtime_binding_for(workspace, descriptor()?, b"account-alpha")?;
    Ok((directory, runtime))
}

#[tokio::test]
async fn clear_runtime_copies_counter_without_job_rows() -> TestResult {
    let (directory, runtime) = runtime_binding()?;
    let runtime = SessionRuntimeBinding::new(runtime.builder.job_counter_seed(17)?);
    let source = runtime.builder.build()?;
    let cleared = runtime_binding_for(
        Arc::new(WorkspacePolicy::host(directory.path(), ".")?),
        descriptor()?,
        b"account-alpha",
    )?
    .with_job_counter(&source)?
    .builder
    .build()?;
    assert_eq!(agent_checkpoint(&cleared).jobs().next_id(), 17);
    assert_eq!(agent_checkpoint(&cleared).jobs().rows(), []);
    source.shutdown().await?;
    cleared.shutdown().await?;
    Ok(())
}

fn sqlite_test_sessions(path: &Path) -> TestResult<AgentSessions> {
    Ok(AgentSessions::new(SessionBackend::sqlite(path)?)?)
}

fn unauthenticated_runtime_binding(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
) -> TestResult<SessionRuntimeBinding> {
    let authority = RuntimeModelAuthority::new(
        &descriptor,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"unauthenticated-account"])?,
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"unauthenticated-credential"],
        )?,
        1,
        timestamp()?,
        None,
    )?;
    let model = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_context_observation(crate::test_model::context_observation()?),
    );
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_model(
        model,
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        LocalDurabilityDisposition::Ephemeral,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok(SessionRuntimeBinding::new(builder))
}

fn one_tool_registry() -> TestResult<FrozenToolRegistry> {
    let definition = ToolDefinition::new(
        ToolName::new("probe")?,
        "1.0.0",
        "Probe one value.",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        }))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::ReadOnly,
    )?;
    let mut registry = ToolRegistryBuilder::default();
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("probe.registration")?,
        ToolExecutorId::new("probe.executor")?,
        plakous_tools::ToolExecutorBindingIdentity::new(1, &[b"probe.executor"])?,
        definition.clone(),
        Arc::new(plakous_test_support::ScriptedTool::new([
            ToolOutcome::success_text("ok"),
        ])),
    ))?;
    Ok(registry.freeze())
}

async fn seeded_service() -> TestResult<(
    TempDir,
    Arc<WorkspacePolicy>,
    AgentSessions,
    Arc<SqliteRowStore>,
    SessionLocator,
)> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:seeded-service")?,
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let locator = session.release().await?;
    Ok((directory, workspace, sessions, store, locator))
}

#[tokio::test]
async fn derived_genesis_locator_equals_created_session_without_mutating_store() -> TestResult {
    let (_directory, workspace, sessions, _store, _) = seeded_service().await?;
    let operation = SessionOperationId::new("create:derived-genesis")?;
    let expected = AgentSessions::genesis_locator_for(&operation)?;
    assert!(sessions.accepted_create(&operation).await?.is_none());
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            operation.clone(),
            runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?;
    assert_eq!(session.locator(), expected);
    assert_eq!(AgentSessions::genesis_locator_for(&operation)?, expected);
    session.release().await?;
    Ok(())
}

async fn install_provider_state(
    store: &dyn RowStore,
    source: SessionLocator,
) -> TestResult<SessionLocator> {
    let opened = store.open(source.session_id()).await?;
    assert_eq!(opened.session.head.checkpoint, source.checkpoint_id());
    let state = ProviderStateRow {
        kind: "responses".into(),
        version: 1,
        epoch: opened.session.history_epoch,
        covered: opened.history.iter().map(|s| s.items().len() as u64).sum(),
        state: b"unproved-provider-state".to_vec(),
    };
    let committed = store
        .commit(Commit {
            session: source.session_id(),
            expected: opened.session.head,
            id: CheckpointId::try_from(Uuid::from_u128(951))?,
            head_kind: store_api::FeedHeadKind::Quiescent,
            next_op: opened.session.next_op,
            rows: vec![RowDelta::ProviderState(ProviderStateWrite::Put(state))],
            facts: Vec::new(),
        })
        .await?;
    Ok(SessionLocator::new(
        committed.session,
        committed.branch,
        committed.head.checkpoint,
    ))
}

const PAID_COMPACTION_CRASH_TEST: &str =
    "sessions::tests::sqlite_paid_compaction_sigkill_reopens_exactly_once";
const PAID_COMPACTION_OPERATION: &str = "compact:sqlite-sigkill-paid";
const PAID_COMPACTION_CHILD_ENV: &str = "PLAKOUS_PAID_COMPACTION_CRASH_CHILD";
const PAID_COMPACTION_ROOT_ENV: &str = "PLAKOUS_PAID_COMPACTION_CRASH_ROOT";
const NO_LOCATOR_CRASH_TEST: &str =
    "sessions::tests::sqlite_no_locator_paid_compaction_sigkill_is_never_redispatched";
const NO_LOCATOR_OPERATION: &str = "compact:sqlite-sigkill-no-locator";
const NO_LOCATOR_RETRY_OPERATION: &str = "compact:sqlite-sigkill-explicit-retry";
const NO_LOCATOR_CHILD_ENV: &str = "PLAKOUS_NO_LOCATOR_CRASH_CHILD";
const NO_LOCATOR_ROOT_ENV: &str = "PLAKOUS_NO_LOCATOR_CRASH_ROOT";
const PAID_COMPACTION_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompactionCrashCut {
    ProviderOutcomeNotCommitted,
    CompletedReceiptLost,
    SuccessNotCommitted,
    SuccessReceiptLost,
}

impl CompactionCrashCut {
    const ALL: [Self; 4] = [
        Self::ProviderOutcomeNotCommitted,
        Self::CompletedReceiptLost,
        Self::SuccessNotCommitted,
        Self::SuccessReceiptLost,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::ProviderOutcomeNotCommitted => "provider-outcome-before-commit",
            Self::CompletedReceiptLost => "completed-after-commit",
            Self::SuccessNotCommitted => "success-before-commit",
            Self::SuccessReceiptLost => "success-after-commit",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cut| cut.name() == value)
    }

    const fn target(self) -> (CompactionCommitStage, CommitCutLocation) {
        match self {
            Self::ProviderOutcomeNotCommitted => (
                CompactionCommitStage::ProviderCompletedWorking,
                CommitCutLocation::Before,
            ),
            Self::CompletedReceiptLost => (
                CompactionCommitStage::ProviderCompletedWorking,
                CommitCutLocation::After,
            ),
            Self::SuccessNotCommitted => (
                CompactionCommitStage::FinalizedSuccess,
                CommitCutLocation::Before,
            ),
            Self::SuccessReceiptLost => (
                CompactionCommitStage::FinalizedSuccess,
                CommitCutLocation::After,
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompactionCommitStage {
    DispatchedWorking,
    ProviderCompletedWorking,
    OutcomeUnknownWorking,
    FinalizedSuccess,
    FinalizedSourcePreserving,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NoLocatorCrashCut {
    /// Exact public model-start seam after durable `Dispatched` Working publication.
    PhysicalDispatch,
    /// Exact SQLite after-commit seam. The provider-outcome/private-publication
    /// interval has no public hook and is therefore not claimed as an exact cut.
    OutcomeUnknown,
    /// Exact SQLite after-commit seam for the one-commit abandonment closure.
    /// There is no working abandonment-evidence head to cut.
    Abandoned,
    BeforeStart,
}

impl NoLocatorCrashCut {
    const ALL: [Self; 4] = [
        Self::PhysicalDispatch,
        Self::OutcomeUnknown,
        Self::Abandoned,
        Self::BeforeStart,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::PhysicalDispatch => "physical-dispatch",
            Self::OutcomeUnknown => "outcome-unknown",
            Self::Abandoned => "abandoned",
            Self::BeforeStart => "dispatched-before-start",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cut| cut.name() == value)
    }

    const fn target(self) -> Option<CompactionCommitStage> {
        match self {
            Self::PhysicalDispatch => None,
            Self::BeforeStart => Some(CompactionCommitStage::DispatchedWorking),
            Self::OutcomeUnknown => Some(CompactionCommitStage::OutcomeUnknownWorking),
            Self::Abandoned => Some(CompactionCommitStage::FinalizedSourcePreserving),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommitCutLocation {
    Before,
    After,
}

#[derive(Clone)]
struct CrashOracle {
    recovery: plakous_test_support::ScriptedRecoveryState,
    starts: Arc<AtomicU32>,
    oracle_path: PathBuf,
    count_path: PathBuf,
}

impl CrashOracle {
    fn persist(&self) -> Result<(), SessionStoreError> {
        let snapshot = self
            .recovery
            .snapshot()
            .map_err(|_| SessionStoreError::corrupt())?;
        durable_test_write(&self.oracle_path, &snapshot)
            .map_err(|_| SessionStoreError::BackendUnavailable)?;
        durable_test_write(
            &self.count_path,
            self.starts.load(Ordering::Acquire).to_string().as_bytes(),
        )
        .map_err(|_| SessionStoreError::BackendUnavailable)
    }
}

fn durable_test_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn compaction_commit_stage(request: &Commit) -> Option<CompactionCommitStage> {
    use crate::sessions::feed::{FeedFact, FeedOperationKind, FeedOperationState};

    if request
        .rows
        .iter()
        .any(|delta| matches!(delta, RowDelta::OpenEpoch { .. }))
    {
        return Some(CompactionCommitStage::FinalizedSuccess);
    }
    if request.rows.iter().any(|delta| {
        matches!(
            delta,
            RowDelta::CloseRoot {
                root: ModelOperationRoot::SessionWorkflow(_),
                ..
            }
        )
    }) {
        return Some(CompactionCommitStage::FinalizedSourcePreserving);
    }
    // Provider evidence is reported before the attempt row settles at workflow closure.
    request.facts.iter().find_map(|fact| match fact {
        FeedFact::OperationAdvanced {
            turn_id: None,
            kind: FeedOperationKind::ProviderAttempt { .. },
            state,
            ..
        } => match state {
            FeedOperationState::Dispatched => Some(CompactionCommitStage::DispatchedWorking),
            FeedOperationState::Completed => Some(CompactionCommitStage::ProviderCompletedWorking),
            FeedOperationState::OutcomeUnknown => {
                Some(CompactionCommitStage::OutcomeUnknownWorking)
            }
            _ => None,
        },
        _ => None,
    })
}

struct CrashCutStore {
    inner: SqliteRowStore,
    cut: Option<CompactionCrashCut>,
    no_locator_cut: Option<NoLocatorCrashCut>,
    armed: Arc<AtomicBool>,
    marker: Option<PathBuf>,
    oracle: Option<CrashOracle>,
    commits: Arc<AtomicUsize>,
    branch_loads: Arc<AtomicUsize>,
}

impl CrashCutStore {
    fn armed(
        inner: SqliteRowStore,
        cut: CompactionCrashCut,
        marker: PathBuf,
        oracle: CrashOracle,
    ) -> Self {
        Self {
            inner,
            cut: Some(cut),
            no_locator_cut: None,
            armed: Arc::new(AtomicBool::new(true)),
            marker: Some(marker),
            oracle: Some(oracle),
            commits: Arc::new(AtomicUsize::new(0)),
            branch_loads: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn observing(inner: SqliteRowStore) -> Self {
        Self {
            inner,
            cut: None,
            no_locator_cut: None,
            armed: Arc::new(AtomicBool::new(false)),
            marker: None,
            oracle: None,
            commits: Arc::new(AtomicUsize::new(0)),
            branch_loads: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn armed_no_locator(
        inner: SqliteRowStore,
        cut: NoLocatorCrashCut,
        marker: PathBuf,
        oracle: CrashOracle,
    ) -> Self {
        Self {
            inner,
            cut: None,
            no_locator_cut: Some(cut),
            armed: Arc::new(AtomicBool::new(true)),
            marker: Some(marker),
            oracle: Some(oracle),
            commits: Arc::new(AtomicUsize::new(0)),
            branch_loads: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn commit_count(&self) -> usize {
        self.commits.load(Ordering::Acquire)
    }

    fn should_cut(
        &self,
        stage: Option<CompactionCommitStage>,
        location: CommitCutLocation,
    ) -> bool {
        let Some(stage) = stage else {
            return false;
        };
        (self
            .cut
            .is_some_and(|cut| cut.target() == (stage, location))
            || (location == CommitCutLocation::After
                && self
                    .no_locator_cut
                    .and_then(NoLocatorCrashCut::target)
                    .is_some_and(|target| target == stage)))
            && self
                .armed
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    async fn mark_and_park(&self) -> Result<(), SessionStoreError> {
        let oracle = self.oracle.as_ref().ok_or(SessionStoreError::corrupt())?;
        let marker = self.marker.as_ref().ok_or(SessionStoreError::corrupt())?;
        oracle.persist()?;
        durable_test_write(marker, b"ready").map_err(|_| SessionStoreError::BackendUnavailable)?;
        std::future::pending::<Result<(), SessionStoreError>>().await
    }
}

impl RowStore for CrashCutStore {
    forward_rows!();
    forward_rows!(usage);
    forward_rows!(reads_and_fork);

    fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
        self.branch_loads.fetch_add(1, Ordering::AcqRel);
        self.inner.open(session)
    }

    fn commit(&self, request: Commit) -> StoreFuture<'_, Committed> {
        self.commits.fetch_add(1, Ordering::AcqRel);
        let stage = compaction_commit_stage(&request);
        Box::pin(async move {
            if self.should_cut(stage, CommitCutLocation::Before) {
                self.mark_and_park().await?;
            }
            let receipt = self.inner.commit(request).await?;
            if self.should_cut(stage, CommitCutLocation::After) {
                self.mark_and_park().await?;
            }
            Ok(receipt)
        })
    }
}

struct CrashRecoveryModel {
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    observation: CountObservation,
    recovery: plakous_test_support::ScriptedRecoveryState,
    starts: Arc<AtomicU32>,
    count_path: PathBuf,
    recovery_locator: bool,
    outcome_unknown: bool,
    start_marker: Option<PathBuf>,
    preparations: AtomicUsize,
    recoveries: AtomicUsize,
}

impl CrashRecoveryModel {
    fn new(
        descriptor: ResolvedModelDescriptor,
        account: &[u8],
        recovery: plakous_test_support::ScriptedRecoveryState,
        starts: Arc<AtomicU32>,
        count_path: PathBuf,
    ) -> TestResult<Arc<Self>> {
        let authority = scripted_authority(&descriptor, account)?;
        Ok(Arc::new(Self {
            descriptor,
            authority,
            observation: crate::test_model::context_observation()?,
            recovery,
            starts,
            count_path,
            recovery_locator: true,
            outcome_unknown: false,
            start_marker: None,
            preparations: AtomicUsize::new(0),
            recoveries: AtomicUsize::new(0),
        }))
    }

    fn no_locator(
        descriptor: ResolvedModelDescriptor,
        account: &[u8],
        starts: Arc<AtomicU32>,
        count_path: PathBuf,
        outcome_unknown: bool,
        start_marker: Option<PathBuf>,
    ) -> TestResult<Arc<Self>> {
        let model = Self::new(
            descriptor,
            account,
            plakous_test_support::ScriptedRecoveryState::new(),
            starts,
            count_path,
        )?;
        let model = Arc::into_inner(model).ok_or("new crash model was unexpectedly shared")?;
        Ok(Arc::new(Self {
            recovery_locator: false,
            outcome_unknown,
            start_marker,
            ..model
        }))
    }

    fn work_counts(&self) -> (usize, usize) {
        (
            self.preparations.load(Ordering::Acquire),
            self.recoveries.load(Ordering::Acquire),
        )
    }
}

impl LanguageModel for CrashRecoveryModel {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        let result = self
            .authority
            .validate(&self.descriptor, checked_at)
            .map(|()| self.authority.clone());
        Box::pin(async move { result })
    }

    fn recover_call(
        self: Arc<Self>,
        request: ModelCallRecoveryRequest,
    ) -> ModelCallRecoveryOperation {
        self.recoveries.fetch_add(1, Ordering::AcqRel);
        let scripted = Arc::new(
            plakous_test_support::ScriptedModel::new(self.descriptor.clone(), [])
                .with_runtime_authority(self.authority.clone())
                .with_context_observation(self.observation.clone())
                .with_call_recovery(self.recovery.clone()),
        );
        scripted.recover_call(request)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        self.preparations.fetch_add(1, Ordering::AcqRel);
        let output = ConversationItem::new(
            EntryId::try_from(Uuid::from_bytes(
                plan.digest().bytes()[..16].try_into().map_err(|_| {
                    ModelPreparationError::rejected(
                        ModelPreparationErrorKind::InvalidConfiguration,
                        "compaction fixture output identity is invalid",
                    )
                })?,
            ))
            .map_err(|_| {
                ModelPreparationError::rejected(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    "compaction fixture output identity is invalid",
                )
            })?,
            Actor::Assistant,
            vec![ContentBlock::Text(
                TextBlock::new("durable paid summary", None).map_err(|_| {
                    ModelPreparationError::rejected(
                        ModelPreparationErrorKind::InvalidConfiguration,
                        "compaction fixture summary is invalid",
                    )
                })?,
            )],
            Provenance::ModelOutput,
        )
        .map_err(|_| {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                "compaction fixture output is invalid",
            )
        })?;
        let steps = if self.outcome_unknown {
            vec![plakous_test_support::ScenarioStep::Emit(
                ModelEvent::ResponseStarted(ResponseStarted::new(None, plan.digest())),
            )]
        } else {
            let response = ModelResponse::new(
                vec![output],
                FinishDetails::new(FinishReason::Stop, None),
                Some(Usage::new(11, 3, 0, 0, 0)),
                None,
                plan.digest(),
            );
            plakous_test_support::single_block_events(response)
                .into_iter()
                .map(plakous_test_support::ScenarioStep::Emit)
                .collect()
        };
        let scenario = plakous_test_support::ModelScenario::new(
            plakous_test_support::ExpectedRequest::PlanDigest(plan.digest()),
            plakous_test_support::ScenarioStart::Immediate,
            steps,
        );
        let scripted =
            plakous_test_support::ScriptedModel::new(self.descriptor.clone(), [scenario])
                .with_runtime_authority(self.authority.clone())
                .with_context_observation(self.observation.clone())
                .with_content_sensitive_observation();
        let scripted = if self.recovery_locator {
            scripted.with_call_recovery(self.recovery.clone())
        } else {
            scripted
        };
        let scripted = Arc::new(scripted);
        let prepared = scripted.prepare_call(plan, context)?;
        let starts = Arc::clone(&self.starts);
        let count_path = self.count_path.clone();
        let start_marker = self.start_marker.clone();
        Ok(prepared.map_start_with_control(move |start| {
            Box::pin(async move {
                let next = starts.fetch_add(1, Ordering::AcqRel).saturating_add(1);
                durable_test_write(&count_path, next.to_string().as_bytes()).map_err(|_| {
                    ModelError::new(
                        ModelErrorKind::Protocol,
                        "physical-start oracle could not be made durable",
                    )
                })?;
                if let Some(marker) = start_marker {
                    durable_test_write(&marker, b"ready").map_err(|_| {
                        ModelError::new(
                            ModelErrorKind::Protocol,
                            "physical-start latch could not be made durable",
                        )
                    })?;
                    std::future::pending::<()>().await;
                }
                start.await
            })
        }))
    }
}

#[derive(Clone)]
struct CompactionCrashPaths {
    root: PathBuf,
    database: PathBuf,
    marker: PathBuf,
    oracle: PathBuf,
    physical_starts: PathBuf,
    source: PathBuf,
}

impl CompactionCrashPaths {
    fn new(root: PathBuf) -> Self {
        Self {
            database: root.join("sessions.sqlite3"),
            marker: root.join("cut.reached"),
            oracle: root.join("provider-oracle.json"),
            physical_starts: root.join("physical-starts"),
            source: root.join("source-locator"),
            root,
        }
    }
}

struct KillCrashChild(Option<Child>);

impl KillCrashChild {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("live paid-compaction child")
    }

    fn sigkill(mut self) -> std::io::Result<std::process::ExitStatus> {
        let child = self.0.as_mut().expect("live paid-compaction child");
        child.kill()?;
        let status = child.wait()?;
        let _ = self.0.take();
        Ok(status)
    }
}

impl Drop for KillCrashChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_compaction_cut(child: &mut Child, marker: &Path) -> TestResult {
    let deadline = Instant::now() + PAID_COMPACTION_WAIT;
    loop {
        if marker.is_file() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(std::io::Error::other(format!(
                "paid-compaction crash child exited before its cut: {status}"
            ))
            .into());
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "paid-compaction crash child did not reach its cut",
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn crash_recovery_runtime_binding(
    workspace: Arc<WorkspacePolicy>,
    model: Arc<CrashRecoveryModel>,
) -> TestResult<SessionRuntimeBinding> {
    let descriptor = model.descriptor.clone();
    let authority = model.authority.clone();
    let model: Arc<dyn LanguageModel> = model;
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_compaction_model(
        model,
        descriptor,
        authority,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let builder = session_builder(configured, registry, workspace)?;
    Ok(SessionRuntimeBinding::new(builder))
}

async fn run_paid_compaction_crash_child(
    cut: CompactionCrashCut,
    paths: &CompactionCrashPaths,
) -> TestResult {
    durable_test_write(&paths.physical_starts, b"0")?;
    let recovery = plakous_test_support::ScriptedRecoveryState::new();
    let starts = Arc::new(AtomicU32::new(0));
    let sqlite = SqliteRowStore::open(&paths.database, MemoryStoreLimits::default())?;
    let store = Arc::new(CrashCutStore::armed(
        sqlite,
        cut,
        paths.marker.clone(),
        CrashOracle {
            recovery: recovery.clone(),
            starts: Arc::clone(&starts),
            oracle_path: paths.oracle.clone(),
            count_path: paths.physical_starts.clone(),
        },
    ));
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Required,
    ))?;
    let workspace = Arc::new(WorkspacePolicy::host(&paths.root, ".")?);
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:sqlite-sigkill-paid")?,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"sqlite-sigkill-account",
            )?,
        ))
        .await?;
    for input in ["older compactable intent", "latest protected intent"] {
        let result = session.agent().prompt(input).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let source = install_provider_state(store.as_ref(), session.release().await?).await?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:sqlite-sigkill-paid")?,
            source,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"sqlite-sigkill-account",
            )?,
        ))
        .await?
    else {
        return Err("provider-state source did not reopen as an attached driver".into());
    };
    durable_test_write(&paths.source, source.to_string().as_bytes())?;
    let model = CrashRecoveryModel::new(
        descriptor()?,
        b"sqlite-sigkill-account",
        recovery,
        starts,
        paths.physical_starts.clone(),
    )?;
    let result = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new(PAID_COMPACTION_OPERATION)?,
            source,
            CompactReason::Manual,
            crash_recovery_runtime_binding(workspace, model)?,
        ))
        .await;
    let _ = session.release().await;
    Err(format!("configured paid-compaction crash cut returned: {result:?}").into())
}

async fn run_no_locator_crash_child(
    cut: NoLocatorCrashCut,
    paths: &CompactionCrashPaths,
) -> TestResult {
    durable_test_write(&paths.physical_starts, b"0")?;
    let recovery = plakous_test_support::ScriptedRecoveryState::new();
    let starts = Arc::new(AtomicU32::new(0));
    let sqlite = SqliteRowStore::open(&paths.database, MemoryStoreLimits::default())?;
    let store = Arc::new(CrashCutStore::armed_no_locator(
        sqlite,
        cut,
        paths.marker.clone(),
        CrashOracle {
            recovery,
            starts: Arc::clone(&starts),
            oracle_path: paths.oracle.clone(),
            count_path: paths.physical_starts.clone(),
        },
    ));
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Required,
    ))?;
    let workspace = Arc::new(WorkspacePolicy::host(&paths.root, ".")?);
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:sqlite-sigkill-no-locator")?,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"sqlite-sigkill-no-locator-account",
            )?,
        ))
        .await?;
    for input in ["older compactable intent", "latest protected intent"] {
        let result = session.agent().prompt(input).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let source = install_provider_state(store.as_ref(), session.release().await?).await?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:sqlite-sigkill-no-locator")?,
            source,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"sqlite-sigkill-no-locator-account",
            )?,
        ))
        .await?
    else {
        return Err("no-locator source did not reopen as an attached driver".into());
    };
    durable_test_write(&paths.source, source.to_string().as_bytes())?;
    let model = CrashRecoveryModel::no_locator(
        descriptor()?,
        b"sqlite-sigkill-no-locator-account",
        starts,
        paths.physical_starts.clone(),
        true,
        (cut == NoLocatorCrashCut::PhysicalDispatch).then(|| paths.marker.clone()),
    )?;
    let compacted = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new(NO_LOCATOR_OPERATION)?,
            source,
            CompactReason::Manual,
            crash_recovery_runtime_binding(Arc::clone(&workspace), model)?,
        ))
        .await?;
    assert!(matches!(
        compacted,
        CompactSessionOutcome::RecoveryRequired {
            ref operation_id,
            ..
        } if operation_id.as_str() == NO_LOCATOR_OPERATION
    ));
    let released = session.release().await?;
    assert_ne!(released, source);
    if cut == NoLocatorCrashCut::Abandoned {
        sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new("open:close-abandoned")?,
                released,
                durable_completing_runtime_binding_for(
                    workspace,
                    descriptor()?,
                    b"sqlite-sigkill-no-locator-account",
                )?,
            ))
            .await?;
    }
    Err(format!("configured no-locator compaction cut returned: {compacted:?}").into())
}

async fn verify_compaction_reopen(
    paths: &CompactionCrashPaths,
    paid: Option<CompactionCrashCut>,
    expected_starts: u32,
) -> TestResult {
    let source: SessionLocator = std::fs::read_to_string(&paths.source)?.parse()?;
    let physical_starts =
        || -> TestResult<u32> { Ok(std::fs::read_to_string(&paths.physical_starts)?.parse()?) };
    assert_eq!(physical_starts()?, expected_starts);
    let starts = Arc::new(AtomicU32::new(expected_starts));
    let model = if paid.is_some() {
        CrashRecoveryModel::new(
            descriptor()?,
            b"sqlite-sigkill-account",
            plakous_test_support::ScriptedRecoveryState::from_snapshot(&std::fs::read(
                &paths.oracle,
            )?)?,
            starts,
            paths.physical_starts.clone(),
        )?
    } else {
        CrashRecoveryModel::no_locator(
            descriptor()?,
            b"sqlite-sigkill-no-locator-account",
            starts,
            paths.physical_starts.clone(),
            false,
            None,
        )?
    };
    let workspace = Arc::new(WorkspacePolicy::host(&paths.root, ".")?);
    let store = Arc::new(CrashCutStore::observing(SqliteRowStore::open(
        &paths.database,
        MemoryStoreLimits::default(),
    )?));
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let before = store.open(source.session_id()).await?;
    assert_eq!(
        before.session.history_epoch,
        u64::from(paid == Some(CompactionCrashCut::SuccessReceiptLost))
    );
    let mut at = SessionLocator::new(
        source.session_id(),
        before.session.branch,
        before.session.head.checkpoint,
    );
    let applied = matches!(
        paid,
        Some(
            CompactionCrashCut::CompletedReceiptLost
                | CompactionCrashCut::SuccessNotCommitted
                | CompactionCrashCut::SuccessReceiptLost
        )
    );
    let operation = SessionOperationId::new(if paid.is_some() {
        PAID_COMPACTION_OPERATION
    } else {
        NO_LOCATOR_OPERATION
    })?;
    let request = |id, locator| -> TestResult<CompactSessionRequest> {
        Ok(CompactSessionRequest::new(
            id,
            locator,
            CompactReason::Manual,
            crash_recovery_runtime_binding(workspace.clone(), model.clone())?,
        ))
    };
    for attempt in 0..2 {
        let commits = store.commit_count();
        let work = model.work_counts();
        let OpenSessionOutcome::Opened { session, .. } = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!("reopen:compaction:{attempt}"))?,
                at,
                crash_recovery_runtime_binding(workspace.clone(), model.clone())?,
            ))
            .await?
        else {
            return Err("reopen failed to settle interrupted compaction".into());
        };
        let settled = session.release().await?;
        if attempt == 1 {
            assert_eq!(settled, at);
            assert_eq!(store.commit_count(), commits);
            assert_eq!(model.work_counts(), work);
        }
        assert_eq!(physical_starts()?, expected_starts);
        let rows = store.open(source.session_id()).await?;
        assert!(rows.open_root.is_none());
        assert_eq!(rows.session.head.checkpoint, settled.checkpoint_id());
        let commits = store.commit_count();
        // Folding a recorded summary measures the successor locally; no cut
        // may ask the provider for a recovery or dispatch another call.
        let measured = model.work_counts();
        assert_eq!(measured.1, 0);
        if !applied || paid == Some(CompactionCrashCut::SuccessReceiptLost) {
            assert_eq!(measured.0, 0);
        }
        let receipt = sessions
            .compact(request(operation.clone(), source)?)
            .await?;
        if applied {
            assert!(matches!(receipt, CompactSessionOutcome::Compacted {
                operation_id, source: from, target, ..
            } if operation_id == operation && from == source && target == settled));
            assert_eq!(rows.session.history_epoch, 1);
            assert_eq!(rows.provider_state, []);
            assert!(
                rows.history
                    .iter()
                    .any(|segment| segment.kind() == HistorySegmentKind::Compaction)
            );
        } else {
            assert!(matches!(receipt, CompactSessionOutcome::Abandoned {
                operation_id, source: from, target
            } if operation_id == operation && from == source && target == settled));
            assert_eq!(rows.session.history_epoch, 0);
            assert_eq!(rows.history, before.history);
            assert_eq!(rows.provider_state, before.provider_state);
        }
        assert_eq!(store.commit_count(), commits);
        assert_eq!(model.work_counts(), measured);
        assert_eq!(physical_starts()?, expected_starts);
        at = settled;
    }
    if paid.is_none() {
        let OpenSessionOutcome::Opened { session, .. } = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new("open:sqlite-sigkill-explicit-retry")?,
                at,
                crash_recovery_runtime_binding(workspace.clone(), model.clone())?,
            ))
            .await?
        else {
            return Err("abandoned compaction did not reopen".into());
        };
        let retry = SessionOperationId::new(NO_LOCATOR_RETRY_OPERATION)?;
        let CompactSessionOutcome::Compacted {
            source: from,
            target,
            ..
        } = sessions.compact(request(retry.clone(), at)?).await?
        else {
            return Err("explicit new operation did not execute".into());
        };
        assert_eq!(from, at);
        assert_ne!(target, at);
        assert_eq!(session.release().await?, target);
        let work = model.work_counts();
        assert!(work.0 > 0);
        assert_eq!(work.1, 0);
        let repeated = sessions.compact(request(retry.clone(), at)?).await?;
        assert!(matches!(repeated, CompactSessionOutcome::Compacted {
            operation_id, source, target: to, ..
        } if operation_id == retry && source == at && to == target));
        assert_eq!(model.work_counts(), work);
        assert_eq!(physical_starts()?, expected_starts + 1);
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_paid_compaction_sigkill_reopens_exactly_once() -> TestResult {
    use std::os::unix::process::ExitStatusExt as _;

    if let Some(cut) = std::env::var(PAID_COMPACTION_CHILD_ENV)
        .ok()
        .as_deref()
        .and_then(CompactionCrashCut::parse)
    {
        let root = std::env::var_os(PAID_COMPACTION_ROOT_ENV)
            .map(PathBuf::from)
            .ok_or("paid-compaction crash child root is missing")?;
        return Box::pin(run_paid_compaction_crash_child(
            cut,
            &CompactionCrashPaths::new(root),
        ))
        .await;
    }

    for cut in CompactionCrashCut::ALL {
        let directory = tempfile::tempdir()?;
        let paths = CompactionCrashPaths::new(directory.path().join(cut.name()));
        std::fs::create_dir(&paths.root)?;
        let child = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(PAID_COMPACTION_CRASH_TEST)
            .arg("--nocapture")
            .env(PAID_COMPACTION_CHILD_ENV, cut.name())
            .env(PAID_COMPACTION_ROOT_ENV, &paths.root)
            .env("RUST_TEST_THREADS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child = KillCrashChild::new(child);
        wait_for_compaction_cut(child.child(), &paths.marker)?;
        let status = child.sigkill()?;
        assert_eq!(status.signal(), Some(9));
        Box::pin(verify_compaction_reopen(&paths, Some(cut), 1)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_no_locator_paid_compaction_sigkill_is_never_redispatched() -> TestResult {
    use std::os::unix::process::ExitStatusExt as _;

    if let Some(cut) = std::env::var(NO_LOCATOR_CHILD_ENV)
        .ok()
        .as_deref()
        .and_then(NoLocatorCrashCut::parse)
    {
        let root = std::env::var_os(NO_LOCATOR_ROOT_ENV)
            .map(PathBuf::from)
            .ok_or("no-locator crash child root is missing")?;
        return Box::pin(run_no_locator_crash_child(
            cut,
            &CompactionCrashPaths::new(root),
        ))
        .await;
    }

    for cut in NoLocatorCrashCut::ALL {
        let directory = tempfile::tempdir()?;
        let paths = CompactionCrashPaths::new(directory.path().join(cut.name()));
        std::fs::create_dir(&paths.root)?;
        let child = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(NO_LOCATOR_CRASH_TEST)
            .arg("--nocapture")
            .env(NO_LOCATOR_CHILD_ENV, cut.name())
            .env(NO_LOCATOR_ROOT_ENV, &paths.root)
            .env("RUST_TEST_THREADS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child = KillCrashChild::new(child);
        wait_for_compaction_cut(child.child(), &paths.marker)?;
        let status = child.sigkill()?;
        assert_eq!(status.signal(), Some(9));
        Box::pin(verify_compaction_reopen(
            &paths,
            None,
            u32::from(cut != NoLocatorCrashCut::BeforeStart),
        ))
        .await?;
    }
    Ok(())
}

#[test]
fn operation_and_locator_are_portable_and_exact() -> Result<(), Box<dyn std::error::Error>> {
    let operation: SessionOperationId = "product:session:create:42".parse()?;
    assert_eq!(operation.as_str(), "product:session:create:42");
    assert!(SessionOperationId::new("contains space").is_err());
    assert!(SessionOperationId::new("x".repeat(MAX_OPERATION_ID_BYTES)).is_ok());
    assert!(SessionOperationId::new("x".repeat(MAX_OPERATION_ID_BYTES + 1)).is_err());

    let locator: SessionLocator = concat!(
        "00000000-0000-0000-0000-000000000001/",
        "00000000-0000-0000-0000-000000000002/",
        "00000000-0000-0000-0000-000000000003"
    )
    .parse()?;
    assert_eq!(locator.to_string().parse::<SessionLocator>()?, locator);
    assert!("not/a/locator".parse::<SessionLocator>().is_err());
    assert!(
        concat!(
            "00000000-0000-0000-0000-000000000000/",
            "00000000-0000-0000-0000-000000000002/",
            "00000000-0000-0000-0000-000000000003"
        )
        .parse::<SessionLocator>()
        .is_err()
    );
    Ok(())
}

#[test]
fn operation_and_session_reservations_are_exclusive_and_released_on_drop() -> TestResult {
    let registry = Arc::new(DriverRegistry::default());
    let operation = SessionOperationId::new("cancelled:create")?;
    let reservation = registry.reserve(&operation)?;
    assert!(matches!(
        registry.reserve(&operation),
        Err(error) if error.kind() == AgentSessionsErrorKind::Ownership
    ));
    drop(reservation);
    drop(registry.reserve(&operation)?);

    let session_id = "00000000-0000-0000-0000-000000015f91".parse::<SessionId>()?;
    let reservation = registry.reserve_session(session_id)?;
    assert!(matches!(
        registry.reserve_session(session_id),
        Err(error) if error.kind() == AgentSessionsErrorKind::Ownership
    ));
    drop(reservation);
    drop(registry.reserve_session(session_id)?);
    Ok(())
}

#[tokio::test]
async fn compact_endpoint_errors_map_to_definitive_ambiguous_or_typed_outcomes() -> TestResult {
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let locator: SessionLocator = "00000000-0000-4000-8000-000000000001/00000000-0000-4000-8000-000000000002/00000000-0000-4000-8000-000000000003".parse()?;
    for endpoint_error in [
        AgentSessionEndpointError::Backpressure,
        AgentSessionEndpointError::Unavailable,
    ] {
        let outcome = sessions
            .map_compact_outcome(
                SessionOperationId::new("compact:unavailable")?,
                locator,
                Err(endpoint_error),
            )
            .await?;
        assert!(
            matches!(outcome, CompactSessionOutcome::Unavailable { source, .. } if source == locator)
        );
    }
    let error = sessions
        .map_compact_outcome(
            SessionOperationId::new("compact:lost-reply")?,
            locator,
            Err(AgentSessionEndpointError::OutcomeUnknown),
        )
        .await
        .expect_err("a lost reply must not claim no admission");
    assert_eq!(error.kind(), AgentSessionsErrorKind::OutcomeUnknown);
    // Busy, stale and rejected endpoints are typed pre-admission refusals.
    for (endpoint_error, kind) in [
        (
            AgentSessionEndpointError::Busy,
            AgentSessionsErrorKind::Busy,
        ),
        (
            AgentSessionEndpointError::Stale {
                session_id: locator.session_id(),
                branch_id: locator.branch_id(),
                checkpoint_id: locator.checkpoint_id(),
            },
            AgentSessionsErrorKind::StaleLocator,
        ),
        (
            AgentSessionEndpointError::Rejected {
                reason: "not a no-admission proof".into(),
            },
            AgentSessionsErrorKind::InvalidInput,
        ),
    ] {
        let error = sessions
            .map_compact_outcome(
                SessionOperationId::new("compact:typed-refusal")?,
                locator,
                Err(endpoint_error),
            )
            .await
            .expect_err("a refused endpoint must not return a compact result");
        assert_eq!(error.kind(), kind);
    }
    Ok(())
}

#[tokio::test]
async fn dropping_attached_session_unregisters_even_with_retained_agent() -> TestResult {
    let (_directory, binding) = runtime_binding()?;
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("drop:registration")?,
            binding,
        ))
        .await?;
    let agent = session.agent().clone();
    let branch = SessionBranchKey::new(agent.session_id(), agent.branch_id());
    assert!(sessions.drivers.endpoint(branch).is_some());
    drop(session);
    assert!(sessions.drivers.endpoint(branch).is_none());
    agent.shutdown().await?;
    Ok(())
}

#[test]
fn compact_request_has_no_caller_summary_cut_or_count_authority()
-> Result<(), Box<dyn std::error::Error>> {
    let locator: SessionLocator = concat!(
        "00000000-0000-0000-0000-000000000001/",
        "00000000-0000-0000-0000-000000000002/",
        "00000000-0000-0000-0000-000000000003"
    )
    .parse()?;
    let status = ContextStatusRequest::new(
        SessionOperationId::new("context:redaction")?,
        locator,
        ContextQuery::WithPendingUserInput("sensitive prompt sentinel".to_owned().into()),
    );
    let debug = format!("{status:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("sensitive prompt sentinel"));

    let (_directory, runtime) = runtime_binding()?;
    let request = CompactSessionRequest::new(
        SessionOperationId::new("compact:1")?,
        locator,
        CompactReason::Manual,
        runtime,
    );
    assert_eq!(request.locator, locator);
    assert_eq!(request.reason, CompactReason::Manual);

    let (_directory, runtime) = runtime_binding()?;
    let request = CompactSessionRequest::new(
        SessionOperationId::new("compact:scheduled-pending")?,
        locator,
        CompactReason::Scheduled,
        runtime,
    )
    .with_pending_user_input("sensitive queued prompt".to_owned().into());
    assert!(matches!(
        request.qualification,
        ContextQuery::WithPendingUserInput(_)
    ));
    let debug = format!("{request:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("sensitive queued prompt"));
    Ok(())
}

#[tokio::test]
async fn pending_compaction_qualification_requires_scheduled_reason()
-> Result<(), Box<dyn std::error::Error>> {
    let locator: SessionLocator = concat!(
        "00000000-0000-0000-0000-000000000001/",
        "00000000-0000-0000-0000-000000000002/",
        "00000000-0000-0000-0000-000000000003"
    )
    .parse()?;
    let (_directory, runtime) = runtime_binding()?;
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let error = sessions
        .compact(
            CompactSessionRequest::new(
                SessionOperationId::new("compact:manual-pending-invalid")?,
                locator,
                CompactReason::Manual,
                runtime,
            )
            .with_pending_user_input("ephemeral pending input".to_owned().into()),
        )
        .await
        .expect_err("manual compaction accepted pending-input qualification");
    assert_eq!(error.kind(), AgentSessionsErrorKind::InvalidInput);
    assert_eq!(error.current_locator(), None);
    Ok(())
}

#[tokio::test]
async fn create_repeat_exact_open_and_release_use_one_public_workflow() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let create_operation = SessionOperationId::new("create:lost-ack-stable")?;

    let created = sessions
        .create(CreateSessionRequest::new(
            create_operation.clone(),
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let CreateSessionOutcome::Created {
        operation_id,
        session,
    } = created;
    assert_eq!(operation_id, create_operation);
    let genesis = session.locator();
    assert_eq!(session.binding().protocol().as_str(), "test.protocol");
    let result = session
        .agent()
        .prompt("advance the exact durable locator")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_ne!(session.locator(), genesis);

    let active_repeat = sessions
        .create(CreateSessionRequest::new(
            create_operation.clone(),
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?,
        ))
        .await;
    let Err(active_repeat) = active_repeat else {
        return Err("one operation attached a second active private driver".into());
    };
    assert_eq!(active_repeat.kind(), AgentSessionsErrorKind::Ownership);
    let active_archive = sessions.archive(session.locator()).await;
    let Err(active_archive) = active_archive else {
        return Err("an attached private driver was archived".into());
    };
    assert_eq!(active_archive.kind(), AgentSessionsErrorKind::Ownership);
    let locator = session.release().await?;
    assert_ne!(locator, genesis);
    assert_eq!(
        sessions.accepted_create(&create_operation).await?,
        Some(genesis)
    );
    let stale = sessions
        .created_job_config(genesis)
        .await
        .expect_err("genesis must not adopt a later head");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(locator));

    let repeated = sessions
        .create(CreateSessionRequest::new(
            create_operation.clone(),
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?,
        ))
        .await;
    let Err(repeated) = repeated else {
        return Err("stale genesis create receipt attached an ordinary driver".into());
    };
    assert_eq!(repeated.kind(), AgentSessionsErrorKind::Integrity);

    let open_operation = SessionOperationId::new("open:exact-after-release")?;
    let opened = sessions
        .open(OpenSessionRequest::new(
            open_operation.clone(),
            locator,
            runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let OpenSessionOutcome::Opened {
        operation_id,
        session,
    } = opened
    else {
        return Err("quiescent exact open unexpectedly required recovery".into());
    };
    assert_eq!(operation_id, open_operation);
    assert_eq!(session.locator(), locator);
    let released = session.release().await?;
    let archived = sessions.archive(released).await?;
    assert_eq!(archived.session_id(), released.session_id());
    assert_eq!(
        archived.archived_revision(),
        archived.previous_revision() + 1
    );
    let deleted = sessions
        .delete(archived.session_id(), archived.archived_revision())
        .await?;
    assert_eq!(deleted.session_id(), released.session_id());
    assert_eq!(deleted.archived_revision(), archived.archived_revision());
    assert_eq!(
        sessions
            .delete(archived.session_id(), archived.archived_revision())
            .await?,
        deleted
    );
    Ok(())
}

#[tokio::test]
async fn recover_effect_evidence_on_quiescent_session_returns_not_required() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let operation = SessionOperationId::new("recover:effect-not-required")?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            operation.clone(),
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"recover-effect-not-required",
            )?,
        ))
        .await?;
    let _ = session
        .agent()
        .prompt("advance to a quiescent checkpoint")
        .await?
        .result()
        .await?;
    let locator = session.release().await?;
    let executor = ToolExecutorId::new("test.recover-effect-executor.v1")?;
    let outcome = ToolOutcome::success_text("terminal evidence")?;
    let request = RecoverEffectEvidenceRequest::new(
        operation.clone(),
        locator,
        1,
        SessionEffectEvidence::prepared(),
        executor.clone(),
        outcome,
    );
    let first = sessions.recover_effect_evidence(request).await?;
    let RecoverEffectEvidenceOutcome::NotRequired {
        ref operation_id,
        source,
    } = first
    else {
        return Err(format!("quiescent effect recovery returned: {first:?}").into());
    };
    assert_eq!(operation_id, &operation);
    assert_eq!(source, locator);
    let retry = RecoverEffectEvidenceRequest::new(
        operation,
        locator,
        1,
        SessionEffectEvidence::prepared(),
        executor,
        ToolOutcome::success_text("terminal evidence")?,
    );
    assert_eq!(sessions.recover_effect_evidence(retry).await?, first);
    Ok(())
}

#[tokio::test]
async fn history_page_on_created_session_returns_page_or_honest_resnapshot() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let operation = SessionOperationId::new("history:page-quiescent")?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            operation,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"history-page-quiescent",
            )?,
        ))
        .await?;
    let _ = session
        .agent()
        .prompt("record one completed turn")
        .await?
        .result()
        .await?;
    let locator = session.release().await?;
    let stale_revision = SessionHistoryPageRequest::new(
        locator,
        locator.checkpoint_id(),
        SessionHistoryVisibility::Metadata,
        SESSION_HISTORY_VISIBILITY_REVISION.saturating_add(1),
        SessionHistoryDirection::Forward,
        32,
        4096,
        None,
    );
    assert_eq!(
        sessions.history_page(stale_revision).await?,
        SessionHistoryPageOutcome::Resnapshot {
            locator,
            reason: SessionHistoryResnapshot::VisibilityRevision,
        }
    );
    let page = sessions
        .history_page(SessionHistoryPageRequest::new(
            locator,
            locator.checkpoint_id(),
            SessionHistoryVisibility::Metadata,
            SESSION_HISTORY_VISIBILITY_REVISION,
            SessionHistoryDirection::Forward,
            32,
            4096,
            None,
        ))
        .await?;
    match page {
        SessionHistoryPageOutcome::Page {
            locator: page_locator,
            visibility,
            history_identity: _,
            items,
            next,
        } => {
            assert_eq!(page_locator, locator);
            assert_eq!(visibility, SessionHistoryVisibility::Metadata);
            assert_ne!(items, [] as [SessionHistoryItem; 0]);
            assert!(items.iter().all(|item| item.display_text().is_none()));
            assert_eq!(next, None);
        }
        other => {
            return Err(format!("quiescent history page returned: {other:?}").into());
        }
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_history_inspection_pages_committed_content_without_mutation() -> TestResult {
    let request = |locator: SessionLocator, visibility, cursor| {
        SessionHistoryPageRequest::new(
            locator,
            locator.checkpoint_id(),
            visibility,
            SESSION_HISTORY_VISIBILITY_REVISION,
            SessionHistoryDirection::Forward,
            1,
            65_536,
            cursor,
        )
    };
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history-inspect.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(SqliteRowStore::open(
        &database,
        MemoryStoreLimits::default(),
    )?);
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("history:inspect:create")?,
            durable_completing_runtime_binding_for(workspace, descriptor()?, b"history-inspect")?,
        ))
        .await?;
    session
        .agent()
        .prompt("read-only committed prompt")
        .await?
        .result()
        .await?;
    let source = session.release().await?;
    let before = store.usage().await?;
    let mut cursor = None;
    let mut first_cursor = None;
    let mut content = Vec::new();
    loop {
        let page = sessions
            .history_page(request(source, SessionHistoryVisibility::Content, cursor))
            .await?;
        let SessionHistoryPageOutcome::Page { items, next, .. } = page else {
            return Err("exact inspection requested a resnapshot".into());
        };
        assert_eq!(items.len(), 1);
        content.extend(items);
        first_cursor = first_cursor.or(next);
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert!(content.len() >= 2);
    let mut cursor = None;
    let mut reverse = Vec::new();
    for _ in 0..content.len() {
        let mut backward = request(source, SessionHistoryVisibility::Content, cursor);
        backward.direction = SessionHistoryDirection::Backward;
        let page = sessions.history_page(backward).await?;
        let SessionHistoryPageOutcome::Page { items, next, .. } = page else {
            return Err("backward inspection requested a resnapshot".into());
        };
        assert_eq!(items.len(), 1);
        reverse.extend(items.into_iter().map(|item| item.entry_id()));
        cursor = next;
    }
    assert!(
        cursor.is_none(),
        "backward EOF must not mint another cursor"
    );
    reverse.reverse();
    assert_eq!(
        reverse,
        content
            .iter()
            .map(SessionHistoryItem::entry_id)
            .collect::<Vec<_>>()
    );
    assert!(
        content
            .iter()
            .any(|item| item.display_text() == Some("read-only committed prompt"))
    );
    let metadata = sessions
        .history_page(request(source, SessionHistoryVisibility::Metadata, None))
        .await?;
    let SessionHistoryPageOutcome::Page { items, .. } = metadata else {
        return Err("metadata inspection requested a resnapshot".into());
    };
    assert!(items.iter().all(|item| item.display_text().is_none()));
    assert_eq!(store.usage().await?, before);
    let revision = store.open(source.session_id()).await?.session.head.revision;
    let current = install_provider_state(store.as_ref(), source).await?;
    assert!(
        store
            .open(current.session_id())
            .await?
            .session
            .head
            .revision
            > revision
    );
    let before = store.usage().await?;
    let stale = sessions
        .history_page(request(source, SessionHistoryVisibility::Content, None))
        .await
        .expect_err("read-only history inspection must not adopt a stale locator");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(current));
    assert_eq!(
        sessions
            .history_page(request(
                current,
                SessionHistoryVisibility::Content,
                first_cursor
            ))
            .await?,
        SessionHistoryPageOutcome::Resnapshot {
            locator: current,
            reason: SessionHistoryResnapshot::Checkpoint,
        }
    );
    assert_eq!(store.usage().await?, before);
    Ok(())
}

#[tokio::test]
async fn facade_open_restores_hosted_working_turn_and_cleans_driver_registration() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = descriptor()?;
    let account = b"hosted-working-account";
    let authority = scripted_authority(&descriptor, account)?;
    let model = Arc::new(HostedPauseModel {
        scripted: Arc::new(
            plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
                .with_runtime_authority(authority)
                .with_context_observation(crate::test_model::context_observation()?),
        ),
        calls: AtomicUsize::new(0),
    });
    let memory = memory_store()?;
    let store = Probe::new(memory, Cut::HostedPause);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:hosted-working")?,
            hosted_pause_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor.clone(),
                account,
                Arc::clone(&model),
            )?,
        ))
        .await?;
    let original = session.agent().prompt("pause on the provider").await?;
    let original_turn = original.id();
    let interrupted = original.result().await?;
    assert!(matches!(
        interrupted.outcome(),
        TurnResultOutcome::RecoveryRequired(error)
            if error.kind() == AgentErrorKind::OutcomeUnknown
    ));
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    let working = session.locator();
    assert!(matches!(
        DriverState::from_rows(&store.open(working.session_id()).await?)?.lifecycle(),
        RuntimeLifecycle::Working {
            recovery_phase: WorkingRecoveryPhase::HostedContinuation,
            ..
        }
    ));
    let _ = session.release().await;
    store.resume_commits();

    let open_operation = SessionOperationId::new("open:hosted-working")?;
    let OpenSessionOutcome::RestoredWorking {
        operation_id,
        session,
        turn,
    } = sessions
        .open(OpenSessionRequest::new(
            open_operation.clone(),
            working,
            hosted_pause_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor.clone(),
                account,
                Arc::clone(&model),
            )?,
        ))
        .await?
    else {
        return Err("supported facade did not restore hosted Working state".into());
    };
    assert_eq!(operation_id, open_operation);
    assert_eq!(turn.turn_id(), original_turn);
    assert!(turn.pending_decision().is_none());

    let repeated = sessions
        .open(OpenSessionRequest::new(
            open_operation,
            working,
            hosted_pause_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor.clone(),
                account,
                Arc::clone(&model),
            )?,
        ))
        .await;
    // Either refusal leaves the branch with its driver: ownership while the
    // head is unchanged, a stale locator once the restored turn committed.
    let driver_kept = |error: &AgentSessionsError| {
        matches!(
            error.kind(),
            AgentSessionsErrorKind::Ownership | AgentSessionsErrorKind::StaleLocator
        )
    };
    assert!(repeated.as_ref().is_err_and(driver_kept));
    let blocked_operation = SessionOperationId::new("open:hosted-working-blocked")?;
    let blocked = sessions
        .open(OpenSessionRequest::new(
            blocked_operation.clone(),
            working,
            hosted_pause_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor.clone(),
                account,
                Arc::clone(&model),
            )?,
        ))
        .await;
    assert!(blocked.as_ref().is_err_and(driver_kept));

    let recovered = turn.result().result().await?;
    assert!(matches!(
        recovered.outcome(),
        TurnResultOutcome::Completed(_)
    ));
    assert_eq!(model.calls.load(Ordering::Acquire), 2);
    let quiescent = session.release().await?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            blocked_operation,
            quiescent,
            hosted_pause_runtime_binding_for(workspace, descriptor, account, model)?,
        ))
        .await?
    else {
        return Err("released recovery registration or failed reservation was retained".into());
    };
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn native_shaped_reopen_accepts_freshness_only_descriptor_rotation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let created_descriptor = descriptor_for_adapter_at(
        "openai.codex.subscription.responses",
        "gpt-5.3-codex-spark",
        "openai.codex.responses.v1",
        Timestamp::new(0, 0)?,
    )?;
    let reopened_descriptor = descriptor_for_adapter_at(
        "openai.codex.subscription.responses",
        "gpt-5.3-codex-spark",
        "openai.codex.responses.v1",
        Timestamp::new(1, 0)?,
    )?;
    assert_ne!(
        created_descriptor.binding_digest()?,
        reopened_descriptor.binding_digest()?,
        "attempt/freshness-sensitive descriptor identity must rotate"
    );
    assert_eq!(
        created_descriptor.semantic_binding_digest()?,
        reopened_descriptor.semantic_binding_digest()?,
        "behavior-bearing descriptor identity must remain exact"
    );

    let create_runtime = completing_runtime_binding_for(
        Arc::clone(&workspace),
        created_descriptor,
        b"native-shaped-codex-account",
    )?;
    let create_binding = create_runtime.target_binding();
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:native-shaped-freshness")?,
            create_runtime,
        ))
        .await?;
    let result = session
        .agent()
        .prompt("persist one native-shaped turn")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let locator = session.release().await?;

    let reopen_runtime = completing_runtime_binding_for(
        workspace,
        reopened_descriptor,
        b"native-shaped-codex-account",
    )?;
    let reopen_binding = reopen_runtime.target_binding();
    assert_eq!(create_binding.protocol(), reopen_binding.protocol());
    assert_eq!(create_binding.route(), reopen_binding.route());
    assert_eq!(create_binding.model(), reopen_binding.model());
    assert_eq!(
        create_binding.selected_provider_configuration(),
        reopen_binding.selected_provider_configuration()
    );
    assert_eq!(
        create_binding.effective_provider_configuration(),
        reopen_binding.effective_provider_configuration()
    );
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:native-shaped-freshness")?,
            locator,
            reopen_runtime,
        ))
        .await?
    else {
        return Err("freshness-only native-shaped reopen was not attached".into());
    };
    assert_eq!(session.locator(), locator);
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn context_status_current_and_pending_are_exact_and_read_only() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let (runtime, model) = runtime_binding_with_model(workspace, descriptor()?, b"context-status")?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:context-status")?,
            runtime,
        ))
        .await?;
    let locator = session.locator();
    let checkpoint = agent_checkpoint(session.agent());
    let history_identity = checkpoint.canonical().history().identity();
    let before = store.open(locator.session_id()).await?;
    let before_stats = store.usage().await?;

    let current = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:current")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    let pending = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:pending")?,
            locator,
            ContextQuery::WithPendingUserInput("ephemeral pending input".to_owned().into()),
        ))
        .await?;
    let SessionContextStatusKind::Available(current) = current.kind() else {
        return Err("current exact status was unavailable".into());
    };
    let SessionContextStatusKind::Available(pending) = pending.kind() else {
        return Err("pending exact status was unavailable".into());
    };
    assert!(matches!(current.kind(), ContextStatusKind::Fits { .. }));
    assert!(matches!(pending.kind(), ContextStatusKind::Fits { .. }));
    assert_ne!(
        current.model_input_identity(),
        pending.model_input_identity()
    );
    assert_eq!(model.captured_records(), [] as [PreparedCallRecord; 0]);
    let after_checkpoint = agent_checkpoint(session.agent());
    assert_eq!(after_checkpoint.id(), checkpoint.id());
    assert_eq!(
        after_checkpoint.canonical().history().identity(),
        history_identity
    );
    assert_branch_unchanged(&store, locator, &before).await?;
    assert_eq!(store.usage().await?, before_stats);
    session.release().await?;
    Ok(())
}

#[cfg(all(feature = "codex", feature = "grok", feature = "claude"))]
#[tokio::test]
async fn context_status_turn_scoped_inspect_reports_overflow_without_operation_root() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let observed = timestamp()?;
    let descriptor = crate::test_model::with_shared_window_context_contract(
        descriptor_without_context_contract("test.route", "test.model")?,
        observed,
        80,
    )?;
    let (runtime, model) = runtime_binding_with_turn_scoped_model(
        workspace,
        descriptor,
        b"turn-scoped-overflow-inspect",
    )?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:turn-scoped-overflow-inspect")?,
            runtime,
        ))
        .await?;
    let locator = session.locator();
    let status = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:turn-scoped-overflow")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    let SessionContextStatusKind::Available(status) = status.kind() else {
        return Err("turn-scoped overflow inspect was unavailable".into());
    };
    assert!(
        matches!(
            status.kind(),
            ContextStatusKind::WouldOverflow(_) | ContextStatusKind::ProtectedOverflow(_)
        ),
        "turn-scoped overflow inspect returned {:?}",
        status.kind()
    );
    assert_eq!(model.captured_records(), [] as [PreparedCallRecord; 0]);
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn context_status_missing_contract_is_available_unavailable_without_start() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let (runtime, model) = runtime_binding_with_model(
        workspace,
        descriptor_without_context_contract("test.route", "test.model")?,
        b"missing-contract",
    )?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:missing-contract")?,
            runtime,
        ))
        .await?;
    let locator = session.locator();
    let before = store.open(locator.session_id()).await?;
    let before_stats = store.usage().await?;
    let status = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:missing-contract")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    assert!(matches!(
        status.kind(),
        SessionContextStatusKind::Available(status)
            if matches!(status.kind(), ContextStatusKind::Unavailable(_))
    ));
    assert_eq!(model.captured_records(), [] as [PreparedCallRecord; 0]);
    assert_branch_unchanged(&store, locator, &before).await?;
    assert_eq!(store.usage().await?, before_stats);
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn exact_open_refuses_build_auth_and_model_drift_and_releases_failed_reservations()
-> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let created = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:build-drift")?,
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let CreateSessionOutcome::Created { session, .. } = created;
    let locator = session.release().await?;

    // The same model and account, but a tool policy a later build would bind.
    let drifted =
        custom_runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?;
    let error = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:build-drift")?,
            locator,
            drifted,
        ))
        .await
        .expect_err("a session this build rebuilds differently opened");
    assert_eq!(
        error.kind(),
        AgentSessionsErrorKind::IncompatibleBuild,
        "{error}"
    );
    assert_eq!(error.incompatible_session(), Some(locator.session_id()));
    assert!(error.to_string().starts_with(&format!(
        "session {} was created by an incompatible build; start a new session",
        locator.session_id()
    )));
    assert!(error.to_string().contains("(reconstruction:"));

    let auth_error = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:auth-drift")?,
            locator,
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-beta")?,
        ))
        .await;
    let Err(auth_error) = auth_error else {
        return Err("changed account authority opened an exact checkpoint".into());
    };
    assert_eq!(auth_error.kind(), AgentSessionsErrorKind::Revalidation);

    let model_error = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:model-drift")?,
            locator,
            runtime_binding_for(
                Arc::clone(&workspace),
                descriptor_for("test.other-route", "test.other-model")?,
                b"account-alpha",
            )?,
        ))
        .await;
    let Err(model_error) = model_error else {
        return Err("changed model binding opened an exact checkpoint".into());
    };
    assert_eq!(model_error.kind(), AgentSessionsErrorKind::Revalidation);
    assert_eq!(model_error.incompatible_session(), None);

    let reopened = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:after-drift")?,
            locator,
            runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let OpenSessionOutcome::Opened { session, .. } = reopened else {
        return Err("failed attachment retained the branch reservation".into());
    };
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn unavailable_compaction_leaves_exact_source_unchanged_and_retries_stable() -> TestResult {
    let (_directory, workspace, sessions, store, locator) = Box::pin(seeded_service()).await?;
    let before = store.open(locator.session_id()).await?;
    let before_stats = store.usage().await?;

    let context = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("context:1")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    assert!(matches!(
        context.kind(),
        SessionContextStatusKind::Unavailable(SessionWorkflowUnavailable::ContextStatus)
    ));
    assert_eq!(context.operation_id().as_str(), "context:1");

    for operation in ["compact:lost-ack", "compact:lost-ack"] {
        let runtime = runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha")?;
        let compact = sessions
            .compact(CompactSessionRequest::new(
                SessionOperationId::new(operation)?,
                locator,
                CompactReason::Scheduled,
                runtime,
            ))
            .await?;
        assert!(matches!(
            compact,
            CompactSessionOutcome::Unavailable {
                source,
                reason: SessionWorkflowUnavailable::Compaction,
                ..
            } if source == locator
        ));
    }

    assert_branch_unchanged(&store, locator, &before).await?;
    assert_eq!(store.usage().await?, before_stats);
    Ok(())
}

#[tokio::test]
async fn attached_compaction_maps_no_dispatch_driver_outcomes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:compact-no-dispatch")?,
            runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"compact-account")?,
        ))
        .await?;
    let source = session.locator();

    let scheduled = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new("compact:scheduled-fits")?,
            source,
            CompactReason::Scheduled,
            compaction_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"compact-account",
                LocalDurabilityDisposition::Ephemeral,
            )?,
        ))
        .await?;
    assert!(matches!(
        scheduled,
        CompactSessionOutcome::NoEligibleRange {
            operation_id,
            source: unchanged,
        } if operation_id.as_str() == "compact:scheduled-fits" && unchanged == source
    ));

    let manual = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new("compact:manual-empty")?,
            source,
            CompactReason::Manual,
            compaction_runtime_binding_for(
                workspace,
                descriptor()?,
                b"compact-account",
                LocalDurabilityDisposition::Ephemeral,
            )?,
        ))
        .await?;
    assert!(matches!(
        manual,
        CompactSessionOutcome::NoEligibleRange {
            operation_id,
            source: unchanged,
        } if operation_id.as_str() == "compact:manual-empty" && unchanged == source
    ));
    assert_eq!(session.locator(), source);
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn compact_returns_finalized_receipt_before_source_freshness() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:compact-finalized")?,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"compact-finalized-account",
            )?,
        ))
        .await?;
    for input in ["older intent", "latest protected intent"] {
        let result = session.agent().prompt(input).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let source = session.locator();
    let operation_id = SessionOperationId::new("compact:finalized-receipt")?;

    let compacted = sessions
        .compact(CompactSessionRequest::new(
            operation_id.clone(),
            source,
            CompactReason::Manual,
            completing_compaction_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"compact-finalized-account",
                LocalDurabilityDisposition::Ephemeral,
            )?,
        ))
        .await?;
    let CompactSessionOutcome::Compacted {
        source: receipt_source,
        target,
        ..
    } = compacted
    else {
        return Err("driver compaction did not publish one complete successor".into());
    };
    assert_eq!(receipt_source, source);
    assert_ne!(target, source);
    assert_eq!(session.locator(), target);

    let repeated = sessions
        .compact(CompactSessionRequest::new(
            operation_id.clone(),
            source,
            CompactReason::Manual,
            completing_compaction_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"compact-finalized-account",
                LocalDurabilityDisposition::Ephemeral,
            )?,
        ))
        .await?;
    assert!(matches!(
        repeated,
        CompactSessionOutcome::Compacted {
            source: repeated_source,
            target: repeated_target,
            ..
        } if repeated_source == source && repeated_target == target
    ));

    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn ordinary_fork_is_exact_source_preserving_and_clears_unproved_state() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:fork-source")?,
            completing_runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"fork-account")?,
        ))
        .await?;
    let result = session
        .agent()
        .prompt("retain canonical history")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let source = install_provider_state(store.as_ref(), session.release().await?).await?;
    let before = store.open(source.session_id()).await?;
    let before_stats = store.usage().await?;

    let operation = SessionOperationId::new("fork:ordinary:stable")?;
    let ForkSessionOutcome::Forked {
        operation_id,
        source: reported_source,
        target,
        portability,
        ..
    } = sessions
        .fork(ForkSessionRequest::new(operation.clone(), source))
        .await?
    else {
        return Err("quiescent ordinary fork did not publish".into());
    };
    assert_eq!(operation_id, operation);
    assert_eq!(reported_source, source);
    assert_eq!(portability, ArtifactPortability::ClearedUnproved);
    assert_ne!(target.branch_id(), source.branch_id());
    let source_after = store.open(source.session_id()).await?;
    assert_ne!(target.session_id(), source.session_id());
    assert_eq!(source_after.session.head, before.session.head);
    let source_manifest = DriverState::from_rows(&source_after)?;
    let forked = store.open(target.session_id()).await?;
    assert_ne!(forked.session.line, source_after.session.line);
    assert_eq!(forked.commands, []);
    let target_manifest = DriverState::from_rows(&forked)?;
    assert!(source_manifest.provider_state().is_some());
    assert!(target_manifest.provider_state().is_none());
    assert_eq!(
        target_manifest.canonical().history(),
        source_manifest.canonical().history()
    );
    assert_eq!(
        target_manifest.canonical().working(),
        source_manifest.canonical().working()
    );
    assert_eq!(
        target_manifest.canonical().stable_prefix(),
        source_manifest.canonical().stable_prefix()
    );
    assert_eq!(target_manifest.binding(), source_manifest.binding());
    assert_eq!(target_manifest.tools(), source_manifest.tools());
    let after_stats = store.usage().await?;
    assert_ne!(after_stats, before_stats);

    let repeated = sessions
        .fork(ForkSessionRequest::new(operation, source))
        .await?;
    assert!(matches!(
        repeated,
        ForkSessionOutcome::Forked {
            source: exact_source,
            target: exact_target,
            portability: ArtifactPortability::ClearedUnproved,
            ..
        } if exact_source == source && exact_target == target
    ));
    assert_eq!(store.usage().await?, after_stats);

    let opened = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:fork-target")?,
            target,
            runtime_binding_for(workspace, descriptor()?, b"fork-account")?,
        ))
        .await?;
    let OpenSessionOutcome::Opened { session, .. } = opened else {
        return Err("compatible fork target did not reopen".into());
    };
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn ordinary_fork_recovers_an_accepted_lost_ack_without_republication() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let inner = memory_store()?;
    let store = Probe::new(inner.clone(), Cut::ForkAck);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store,
        RuntimeDurability::Disabled,
    ))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:fork-lost-ack")?,
            runtime_binding_for(workspace, descriptor()?, b"lost-ack-account")?,
        ))
        .await?;
    let source = session.release().await?;
    let before = inner.usage().await?;
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:lost-ack")?,
            source,
        ))
        .await?
    else {
        return Err("accepted fork ack loss was not exactly recovered".into());
    };
    let after = inner.usage().await?;
    assert_ne!(before, after);
    assert_ne!(target.session_id(), source.session_id());
    assert_ne!(target.branch_id(), source.branch_id());
    Ok(())
}

#[tokio::test]
async fn fork_receipt_retry_survives_later_heads_and_conflicting_reuse_fails() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:historical-fork")?,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"historical-account",
            )?,
        ))
        .await?;
    let source = session.release().await?;
    let operation = SessionOperationId::new("fork:historical-retry")?;
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::new(operation.clone(), source))
        .await?
    else {
        return Err("initial fork did not publish".into());
    };

    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:advance-source")?,
            source,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"historical-account",
            )?,
        ))
        .await?
    else {
        return Err("source did not reopen".into());
    };
    let outcome = session
        .agent()
        .prompt("advance source head")
        .await?
        .result()
        .await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let active_source = session.locator();
    let ForkSessionOutcome::Forked { target: copy, .. } = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:while-attached")?,
            active_source,
        ))
        .await?
    else {
        return Err("attached quiescent source did not fork".into());
    };
    assert_ne!(copy.session_id(), active_source.session_id());
    assert_eq!(
        sessions.export_history(copy).await?,
        sessions.export_history(active_source).await?
    );
    let current_source = session.release().await?;
    assert_eq!(current_source, active_source);

    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:advance-target")?,
            target,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"historical-account",
            )?,
        ))
        .await?
    else {
        return Err("target did not reopen".into());
    };
    let outcome = session
        .agent()
        .prompt("advance target head")
        .await?
        .result()
        .await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let current_target = session.release().await?;
    assert_ne!(current_source, source);
    assert_ne!(current_target, target);
    let before_retry = store.usage().await?;

    let recovered = sessions
        .fork(ForkSessionRequest::new(operation.clone(), source))
        .await?;
    assert!(matches!(
        recovered,
        ForkSessionOutcome::Forked {
            source: exact_source,
            target: exact_target,
            ..
        } if exact_source == source && exact_target == target
    ));
    assert_eq!(store.usage().await?, before_retry);

    let stale = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:new-from-stale")?,
            source,
        ))
        .await
        .expect_err("a new operation published from a stale locator");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(current_source));
    assert_eq!(store.usage().await?, before_retry);

    let conflicting_runtime = runtime_binding_for(
        workspace,
        descriptor_for("conflicting.route", "conflicting.model")?,
        b"conflicting-account",
    )?;
    let conflicting_target = conflicting_runtime.target_binding();
    let conflicting = Box::pin(sessions.rebind(RebindSessionRequest::new(
        operation.clone(),
        source,
        conflicting_target,
        conflicting_runtime,
    )))
    .await
    .expect_err("one operation identity accepted contradictory branch semantics");
    assert_eq!(conflicting.kind(), AgentSessionsErrorKind::IdentityConflict);
    assert_eq!(store.usage().await?, before_retry);
    Ok(())
}

#[tokio::test]
async fn rebind_requires_fresh_matching_authority_and_recovers_without_reauth() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:rebind-source")?,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let outcome = session
        .agent()
        .prompt("preserve history on rebind")
        .await?
        .result()
        .await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let source = session.release().await?;
    let source_loaded = store.open(source.session_id()).await?;
    let source_manifest = DriverState::from_rows(&source_loaded)?;
    let target_descriptor =
        descriptor_for_adapter("target.route", "target.model", "target.adapter")?;
    let target_runtime = runtime_binding_for(
        Arc::clone(&workspace),
        target_descriptor.clone(),
        b"account-beta",
    )?;
    let target_selector = target_runtime.target_binding();
    let operation = SessionOperationId::new("rebind:exact-stable")?;

    let RebindSessionOutcome::Rebound {
        operation_id,
        source: reported_source,
        target,
        portability,
        binding,
        ..
    } = Box::pin(sessions.rebind(RebindSessionRequest::new(
        operation.clone(),
        source,
        target_selector.clone(),
        target_runtime,
    )))
    .await?
    else {
        return Err("quiescent explicit rebind did not publish".into());
    };
    assert_eq!(operation_id, operation);
    assert_eq!(reported_source, source);
    assert_eq!(portability, ArtifactPortability::ClearedUnproved);
    assert_eq!(binding.protocol(), target_selector.protocol());
    assert_eq!(binding.route(), target_selector.route());
    assert_eq!(binding.model(), target_selector.model());
    assert_ne!(
        binding.account_reference(),
        source_manifest.binding().account().subject()
    );
    assert_eq!(binding.profile_reference(), "target.adapter");

    assert_eq!(source.session_id(), target.session_id());
    let target_manifest = DriverState::from_rows(&store.open(target.session_id()).await?)?;
    assert_eq!(
        target_manifest.binding().protocol(),
        target_selector.protocol()
    );
    assert_eq!(target_manifest.binding().route(), target_selector.route());
    assert_eq!(
        target_manifest.binding().requested_model(),
        target_selector.model()
    );
    assert_eq!(
        target_manifest.binding().account().subject(),
        binding.account_reference()
    );
    assert_eq!(
        target_manifest.canonical().history(),
        source_manifest.canonical().history()
    );
    assert_eq!(
        target_manifest.canonical().working(),
        source_manifest.canonical().working()
    );
    assert_eq!(target_manifest.ledger(), source_manifest.ledger());
    assert_eq!(target_manifest.tools(), source_manifest.tools());
    assert_ne!(
        target_manifest.harness_plan_component(),
        source_manifest.harness_plan_component()
    );
    assert_ne!(
        target_manifest.canonical().stable_prefix(),
        source_manifest.canonical().stable_prefix()
    );
    assert!(target_manifest.provider_state().is_none());
    assert!(
        target_manifest
            .canonical()
            .context()
            .occupancy_anchor()
            .is_none()
    );
    assert_eq!(
        target_manifest
            .canonical()
            .context()
            .transition()
            .map(RuntimeContextTransition::kind),
        Some(RuntimeContextTransitionKind::Rebind)
    );
    assert_ne!(
        target_manifest.canonical().context().affinity().identity(),
        source_manifest.canonical().context().affinity().identity()
    );

    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:rebound-target")?,
            target,
            runtime_binding_for(
                Arc::clone(&workspace),
                target_descriptor.clone(),
                b"account-beta",
            )?,
        ))
        .await?
    else {
        return Err("fresh rebind target did not reopen with its exact builder".into());
    };
    session.release().await?;
    // The rebind replaced the session head: the old locator is stale.
    let superseded = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:rebound-source")?,
            source,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await
        .expect_err("a rebind source opened for work");
    assert_eq!(superseded.kind(), AgentSessionsErrorKind::StaleLocator);
    let accepted_stats = store.usage().await?;

    let recovered = Box::pin(sessions.rebind(RebindSessionRequest::new(
        operation.clone(),
        source,
        target_selector.clone(),
        unauthenticated_runtime_binding(Arc::clone(&workspace), target_descriptor.clone())?,
    )))
    .await?;
    assert!(matches!(
        recovered,
        RebindSessionOutcome::Rebound {
            source: exact_source,
            target: exact_target,
            binding: recovered_binding,
            ..
        } if exact_source == source
            && exact_target == target
            && recovered_binding == binding
    ));
    assert_eq!(store.usage().await?, accepted_stats);

    let changed_account_runtime = runtime_binding_for(
        Arc::clone(&workspace),
        target_descriptor.clone(),
        b"account-gamma",
    )?;
    let changed_account_target = changed_account_runtime.target_binding();
    let changed_account = Box::pin(sessions.rebind(RebindSessionRequest::new(
        operation.clone(),
        source,
        changed_account_target,
        changed_account_runtime,
    )))
    .await
    .expect_err("same operation accepted a changed target account authority");
    assert_eq!(
        changed_account.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );
    assert_eq!(store.usage().await?, accepted_stats);

    let mismatched_selector = SessionTargetBinding::new(
        ProtocolId::new("test.protocol")?,
        RouteId::new("wrong.selector")?,
        ModelId::new("wrong.model")?,
        target_selector.selected_provider_configuration(),
        target_selector.effective_provider_configuration(),
        target_selector.account_binding(),
    );
    let selector_error = Box::pin(sessions.rebind(RebindSessionRequest::new(
        SessionOperationId::new("rebind:wrong-selector")?,
        target,
        mismatched_selector,
        runtime_binding_for(
            Arc::clone(&workspace),
            target_descriptor.clone(),
            b"account-beta",
        )?,
    )))
    .await
    .expect_err("selector-only authority published a rebind");
    assert_eq!(selector_error.kind(), AgentSessionsErrorKind::Revalidation);

    let auth_error = Box::pin(sessions.rebind(RebindSessionRequest::new(
        SessionOperationId::new("rebind:missing-auth")?,
        target,
        target_selector.clone(),
        unauthenticated_runtime_binding(Arc::clone(&workspace), target_descriptor.clone())?,
    )))
    .await
    .expect_err("missing fresh target auth published a rebind");
    assert_eq!(auth_error.kind(), AgentSessionsErrorKind::Revalidation);

    let other_directory = tempfile::tempdir()?;
    let other_workspace = Arc::new(WorkspacePolicy::host(other_directory.path(), ".")?);
    let workspace_error = Box::pin(sessions.rebind(RebindSessionRequest::new(
        SessionOperationId::new("rebind:workspace-drift")?,
        target,
        target_selector.clone(),
        runtime_binding_for(other_workspace, target_descriptor.clone(), b"account-beta")?,
    )))
    .await
    .expect_err("workspace drift published a rebind");
    assert_eq!(workspace_error.kind(), AgentSessionsErrorKind::Revalidation);

    let unauthorized_tool_runtime = runtime_binding_with_registry(
        Arc::clone(&workspace),
        target_descriptor.clone(),
        b"account-beta",
        one_tool_registry()?,
    )?;
    let unauthorized_tool_target = unauthorized_tool_runtime.target_binding();
    let tool_error = Box::pin(sessions.rebind(RebindSessionRequest::recompiling_target(
        SessionOperationId::new("rebind:canonical-tool-drift")?,
        target,
        unauthorized_tool_target,
        unauthorized_tool_runtime,
    )))
    .await
    .expect_err("target presentation added canonical tool authority");
    assert_eq!(tool_error.kind(), AgentSessionsErrorKind::Revalidation);

    let plain_runtime = runtime_binding_for(
        Arc::clone(&workspace),
        target_descriptor.clone(),
        b"account-beta",
    )?;
    let second_source = Box::pin(sessions.rebind(RebindSessionRequest::recompiling_target(
        SessionOperationId::new("rebind:target-presentation-from-source")?,
        source,
        plain_runtime.target_binding(),
        plain_runtime,
    )))
    .await
    .expect_err("a superseded source rebound a second time");
    assert_eq!(second_source.kind(), AgentSessionsErrorKind::StaleLocator);
    let accepted_stats_after_tool_rebind = store.usage().await?;

    let policy_binding = runtime_binding_for(workspace, target_descriptor, b"account-beta")?;
    let policy_error = Box::pin(
        sessions.rebind(RebindSessionRequest::new(
            SessionOperationId::new("rebind:policy-drift")?,
            target,
            target_selector,
            SessionRuntimeBinding::new(
                policy_binding
                    .builder
                    .tool_policy(Arc::new(AlwaysAllowPolicy)),
            ),
        )),
    )
    .await
    .expect_err("effect-policy drift published a rebind");
    assert_eq!(policy_error.kind(), AgentSessionsErrorKind::Revalidation);
    assert_eq!(store.usage().await?, accepted_stats_after_tool_rebind);
    Ok(())
}

/// A fork that recompiles lands on the instruction files as they are now and
/// keeps the source's history and binding; an exact fork and an exact reopen
/// keep the pinned sources, and a recompiling fork onto another target is a
/// rebind, not a fork.
#[tokio::test]
async fn recompiling_fork_rereads_changed_instruction_sources() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let instructed = |instructions: &str| {
        instructed_runtime_binding_for(
            Arc::clone(&workspace),
            descriptor()?,
            b"account-alpha",
            instructions,
        )
    };
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:fork-instructed-source")?,
            instructed("instructions as the session started")?,
        ))
        .await?;
    let outcome = session.agent().prompt("work").await?.result().await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let source = session.release().await?;
    let source_head = store.open(source.session_id()).await?.session.head;
    let opened_sources = |locator: SessionLocator, operation: &'static str| {
        let sessions = &sessions;
        let workspace = Arc::clone(&workspace);
        async move {
            let history = sessions
                .load_exact(locator, "test")
                .await?
                .checkpoint
                .canonical()
                .history()
                .identity();
            let OpenSessionOutcome::Opened { session, .. } = sessions
                .open(OpenSessionRequest::new(
                    SessionOperationId::new(operation)?,
                    locator,
                    runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
                ))
                .await?
            else {
                return Err::<_, Box<dyn std::error::Error>>("the fork did not reopen".into());
            };
            let contents = session
                .agent()
                .harness_plan()
                .instructions()
                .sources()
                .iter()
                .map(|source| source.content().to_owned())
                .collect::<Vec<_>>();
            session.release().await?;
            Ok((contents, history))
        }
    };
    let source_history = sessions
        .load_exact(source, "test")
        .await?
        .checkpoint
        .canonical()
        .history()
        .identity();

    let forked = |operation: &'static str, runtime| {
        let sessions = &sessions;
        Box::pin(async move {
            let ForkSessionOutcome::Forked { target, .. } = sessions
                .fork(ForkSessionRequest::recompiling(
                    SessionOperationId::new(operation)?,
                    source,
                    runtime,
                ))
                .await?
            else {
                return Err::<_, Box<dyn std::error::Error>>("the fork did not land".into());
            };
            Ok(target)
        })
    };
    let unchanged = forked(
        "fork:recompiled-unchanged",
        instructed("instructions as the session started")?,
    )
    .await?;
    assert_eq!(
        opened_sources(unchanged, "open:recompiled-unchanged").await?,
        (
            vec!["instructions as the session started".to_owned()],
            source_history
        )
    );

    let edited = forked(
        "fork:recompiled-edited",
        instructed("instructions after the file was edited")?,
    )
    .await?;
    assert_eq!(
        opened_sources(edited, "open:recompiled-edited").await?,
        (
            vec!["instructions after the file was edited".to_owned()],
            source_history
        ),
        "the fork re-reads the instruction files and keeps the source's history"
    );
    for instructions in [
        "instructions after the file was edited",
        "instructions as the session started",
    ] {
        assert_eq!(
            forked("fork:recompiled-edited", instructed(instructions)?).await?,
            edited,
            "a replayed fork recovers its published receipt"
        );
    }
    assert_eq!(
        forked(
            "fork:recompiled-unchanged",
            instructed("instructions after the file was edited")?,
        )
        .await?,
        unchanged
    );

    let exact = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:exact-instructions")?,
            source,
        ))
        .await?;
    let ForkSessionOutcome::Forked { target: exact, .. } = exact else {
        return Err("the exact fork did not land".into());
    };
    assert_eq!(
        opened_sources(exact, "open:exact-fork").await?.0,
        ["instructions as the session started"]
    );

    let elsewhere = instructed_runtime_binding_for(
        Arc::clone(&workspace),
        descriptor_for_adapter("target.route", "target.model", "target.adapter")?,
        b"account-beta",
        "instructions after the file was edited",
    )?;
    let refused = sessions
        .fork(ForkSessionRequest::recompiling(
            SessionOperationId::new("fork:recompiled-elsewhere")?,
            source,
            elsewhere,
        ))
        .await
        .expect_err("a recompiling fork changed its binding");
    assert!(refused.to_string().contains("rebind"), "{refused}");

    assert_eq!(
        store.open(source.session_id()).await?.session.head,
        source_head,
        "the source branch is never rewritten"
    );
    assert_eq!(
        opened_sources(source, "open:fork-source-after").await?.0,
        ["instructions as the session started"],
        "an exact reopen keeps the pinned instruction sources"
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_reboot_retries_attach_fresh_runtime_without_republishing_history() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("reboot-workflows.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let open_store = || -> TestResult<_> {
        let store = Arc::new(SqliteRowStore::open(
            &database,
            MemoryStoreLimits::default(),
        )?);
        let sessions = sessions_over(&store, RuntimeDurability::Required)?;
        Ok((store, sessions))
    };
    let binding =
        || durable_runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"reboot-account");
    let create_operation = SessionOperationId::new("reboot:create")?;
    let fork_operation = SessionOperationId::new("reboot:fork")?;
    let (store, sessions) = open_store()?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            create_operation.clone(),
            binding()?,
        ))
        .await?;
    let source = session.release().await?;
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::new(fork_operation.clone(), source))
        .await?
    else {
        return Err("initial reboot fixture fork did not publish".into());
    };
    let before = store.usage().await?;
    drop((sessions, store));

    let (store, sessions) = open_store()?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(create_operation, binding()?))
        .await?;
    assert_eq!(session.locator(), source);
    assert_eq!(session.release().await?, source);
    let recovered = sessions
        .fork(ForkSessionRequest::new(fork_operation, source))
        .await?;
    assert!(
        matches!(recovered, ForkSessionOutcome::Forked { target: recovered, .. } if recovered == target)
    );
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("reboot:open-target")?,
            target,
            binding()?,
        ))
        .await?
    else {
        return Err("recovered target did not attach a runtime".into());
    };
    assert_eq!(session.release().await?, target);
    let after = store.usage().await?;
    assert_eq!(after, before);
    Ok(())
}

async fn interrupt_prompt(
    session: OpenedSession,
    store: &Probe,
) -> TestResult<(SessionLocator, TurnId)> {
    let turn = session.agent().prompt("interrupted prompt").await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::RecoveryRequired(_)),
        "{:?}",
        result.outcome()
    );
    let locator = session.locator();
    let _ = session.release().await;
    store.resume_commits();
    let rows = store.open(locator.session_id()).await?;
    assert_eq!(rows.session.head.checkpoint, locator.checkpoint_id());
    assert!(rows.open_root.is_some());
    Ok((locator, turn_id))
}

#[tokio::test]
async fn sqlite_recovery_inspection_reports_working_obligations_without_mutation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("working-inspect.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(
        Arc::new(SqliteRowStore::open(
            &database,
            MemoryStoreLimits::default(),
        )?),
        Cut::Prepared,
    );
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("inspect:working:create")?,
            durable_completing_runtime_binding_for(
                workspace,
                descriptor()?,
                b"working-inspect-account",
            )?,
        ))
        .await?;
    assert!(sessions.head_is_quiescent(session.locator()).await?);
    let (head, _) = interrupt_prompt(session, &store).await?;
    let wal = PathBuf::from(format!("{}-wal", database.display()));
    assert!(
        wal.metadata()?.len() > 0,
        "working head must remain in a live WAL"
    );
    let before = store.usage().await?;
    let (inspection, report) = rehearsal::inspect(&sessions, head).await?;
    let report = report.ok_or("working head reported quiescent")?;
    let page = sessions
        .history_page(SessionHistoryPageRequest::new(
            head,
            head.checkpoint_id(),
            SessionHistoryVisibility::Content,
            SESSION_HISTORY_VISIBILITY_REVISION,
            SessionHistoryDirection::Forward,
            32,
            4096,
            None,
        ))
        .await?;
    let SessionHistoryPageOutcome::Page { items, next, .. } = page else {
        return Err("Working inspection requested a resnapshot".into());
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].display_text(), Some("interrupted prompt"));
    assert!(next.is_none());
    assert_eq!(report.locator(), head);
    assert_eq!(report.phase(), SessionRecoveryPhase::DispatchEvidence);
    assert_eq!(report.obligations().len(), 2);
    assert_eq!(
        inspection.outcome,
        rehearsal::OfflineReopenOutcome::RecoversAbandonedTurn
    );
    assert!(inspection.job_config_verified);
    assert_eq!(report.obligations()[0].operation_id(), 1);
    assert_eq!(
        report.obligations()[0].action(),
        SessionRecoveryAction::FinalizationRequired
    );
    assert_eq!(report.obligations()[1].operation_id(), 2);
    assert_eq!(
        report.obligations()[1].action(),
        SessionRecoveryAction::ProviderEvidenceRequired
    );
    assert_eq!(store.usage().await?, before);
    Ok(())
}

#[tokio::test]
async fn exact_open_reports_stale_head_and_never_substitutes_current() -> TestResult {
    let (_directory, workspace, sessions, store, current) = Box::pin(seeded_service()).await?;
    let stale = SessionLocator::new(
        current.session_id(),
        current.branch_id(),
        CheckpointId::try_from(Uuid::from_u128(999))?,
    );
    let before = store.open(current.session_id()).await?;
    let status_error = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:stale")?,
            stale,
            ContextQuery::Current,
        ))
        .await;
    let Err(status_error) = status_error else {
        return Err("a stale selector produced context status".into());
    };
    assert_eq!(status_error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(status_error.current_locator(), Some(current));
    let runtime = runtime_binding_for(workspace, descriptor()?, b"account-alpha")?;
    let result = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:stale")?,
            stale,
            runtime,
        ))
        .await;
    let Err(error) = result else {
        return Err("a stale selector opened the current head".into());
    };
    assert_eq!(error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(error.current_locator(), Some(current));
    let fork_error = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:stale")?,
            stale,
        ))
        .await
        .expect_err("a stale selector published a fork");
    assert_eq!(fork_error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(fork_error.current_locator(), Some(current));
    assert_branch_unchanged(&store, current, &before).await?;
    Ok(())
}

#[tokio::test]
async fn scripted_working_checkpoint_is_recovery_only_and_never_mutated() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let runtime = completing_runtime_binding_for(workspace, descriptor()?, b"working")?;
    let store = Probe::new(memory_store()?, Cut::Prepared);
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("working:create")?,
            runtime,
        ))
        .await?;
    let (working_locator, _) = interrupt_prompt(session, &store).await?;
    let before = store.open(working_locator.session_id()).await?;
    let before_stats = store.usage().await?;
    let (_directory, compact_runtime) = runtime_binding()?;
    let compact = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new("working:compact")?,
            working_locator,
            CompactReason::Manual,
            compact_runtime,
        ))
        .await?;
    let CompactSessionOutcome::RecoveryRequired {
        operation_id,
        recovery,
        ..
    } = &compact
    else {
        return Err("working compact returned ordinary runtime authority".into());
    };
    assert_eq!(operation_id.as_str(), "working:compact");
    assert_eq!(recovery.locator(), working_locator);
    let provider_obligation = recovery
        .obligations()
        .iter()
        .copied()
        .find(|obligation| obligation.action() == SessionRecoveryAction::ProviderEvidenceRequired)
        .ok_or("working recovery omitted provider obligation")?;
    let fork = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("working:fork")?,
            working_locator,
        ))
        .await?;
    assert!(matches!(
        fork,
        ForkSessionOutcome::RecoveryRequired {
            operation_id,
            recovery,
        } if operation_id.as_str() == "working:fork"
            && recovery.locator() == working_locator
    ));
    let target_descriptor = descriptor_for("working.target", "working.target")?;
    let target_runtime = runtime_binding_for(
        Arc::new(WorkspacePolicy::host(directory.path(), ".")?),
        target_descriptor,
        b"working-target-account",
    )?;
    let target_binding = target_runtime.target_binding();
    let rebind = Box::pin(sessions.rebind(RebindSessionRequest::new(
        SessionOperationId::new("working:rebind")?,
        working_locator,
        target_binding,
        target_runtime,
    )))
    .await?;
    assert!(matches!(
        rebind,
        RebindSessionOutcome::RecoveryRequired {
            operation_id,
            recovery,
        } if operation_id.as_str() == "working:rebind"
            && recovery.locator() == working_locator
    ));
    assert_eq!(store.usage().await?, before_stats);

    assert_eq!(before, store.open(working_locator.session_id()).await?);
    assert_eq!(provider_obligation.operation_id(), 2);

    Ok(())
}

mod portable_history {
    use super::*;
    use plakous_model::{
        CallId, CompactionBlock, DataClassification, HistorySegment, OpaqueBlock, OpaqueFallback,
        ReasoningBlock, ReasoningVisibility, ReplayEnvelope, ReplayKindId, ReplayScope,
        ToolCallBlock, ToolCallState, ToolCorrelation, ToolExecutionOwner, ToolResultBlock,
        ToolResultKind, ToolResultPart, hex_lower,
    };

    type CapturedHistory = Arc<Mutex<Option<Vec<HistorySegment>>>>;

    pub(super) fn capturing_binding(
        workspace: Arc<WorkspacePolicy>,
        descriptor: ResolvedModelDescriptor,
        account: &[u8],
    ) -> TestResult<(SessionRuntimeBinding, CapturedHistory)> {
        let authority = scripted_authority(&descriptor, account)?;
        let scripted = Arc::new(
            plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
                .with_runtime_authority(authority.clone())
                .with_context_observation(crate::test_model::context_observation()?)
                .with_call_recovery(plakous_test_support::ScriptedRecoveryState::new()),
        );
        let history = Arc::new(Mutex::new(None));
        let model: Arc<dyn LanguageModel> = {
            let history = Arc::clone(&history);
            Arc::new(scripted.with_preparer(move |scripted, plan, context| {
                *test_lock(&history) = Some(plan.request().input().history().segments().to_vec());
                prepare_completion(scripted, plan, context)
            }))
        };
        let registry = ToolRegistryBuilder::default().freeze();
        let configured = crate::test_model::configured_model(
            model,
            descriptor,
            authority,
            registry.definitions().iter().cloned(),
            LocalDurabilityDisposition::DurableRequired,
            OutputBoundDisposition::Enforced(
                NonZeroU32::new(128).ok_or("nonzero session output bound")?,
            ),
        )?;
        let builder = session_builder(configured, registry, workspace)?;
        Ok((SessionRuntimeBinding::new(builder), history))
    }

    fn entry(value: u128, actor: Actor, blocks: Vec<ContentBlock>) -> TestResult<ConversationItem> {
        let provenance = if actor == Actor::User {
            Provenance::UserInput
        } else {
            Provenance::ModelOutput
        };
        Ok(ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(value))?,
            actor,
            blocks,
            provenance,
        )?)
    }

    fn replay(kind: &str) -> TestResult<ReplayEnvelope> {
        Ok(ReplayEnvelope::new(
            ProtocolId::new("test.protocol")?,
            None,
            ReplayScope::ExactModel(ModelId::new("test.model")?),
            ReplayKindId::new(kind)?,
            1,
            DataClassification::Sensitive,
            serde_json::value::RawValue::from_string("\"opaque-bytes\"".to_owned())?,
        )?)
    }

    fn text(content: &str) -> TestResult<ContentBlock> {
        Ok(ContentBlock::Text(TextBlock::new(content, None)?))
    }

    /// A conversation with every carried shape: a native compaction item,
    /// user and assistant text, visible and opaque reasoning with replay,
    /// opaque content with and without a fallback summary, and a tool
    /// exchange.
    pub(super) fn carried_segments() -> TestResult<Vec<HistorySegment>> {
        let call_id = CallId::try_from(Uuid::from_u128(0xca11))?;
        let correlation = ToolCorrelation::default();
        Ok(vec![
            HistorySegment::new(
                HistorySegmentKind::Compaction,
                vec![entry(
                    0x10,
                    Actor::Assistant,
                    vec![ContentBlock::Compaction(
                        CompactionBlock::new("opaque-compaction-ciphertext")?
                            .with_native_item("native-compaction".to_owned()),
                    )],
                )?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![entry(0x11, Actor::User, vec![text("read the seed file")?])?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::ReasoningReplay,
                vec![entry(
                    0x12,
                    Actor::Assistant,
                    vec![
                        ContentBlock::Reasoning(ReasoningBlock::new(
                            ReasoningVisibility::Summary,
                            Some("look at the file first".to_owned()),
                            Some(replay("test.reasoning")?),
                        )?),
                        ContentBlock::Reasoning(ReasoningBlock::new(
                            ReasoningVisibility::OpaqueReplay,
                            None,
                            Some(replay("test.encrypted")?),
                        )?),
                        ContentBlock::Opaque(OpaqueBlock::new(
                            replay("test.annotation")?,
                            OpaqueFallback::SemanticSummary("cited seed.txt".to_owned()),
                        )?),
                        ContentBlock::Opaque(OpaqueBlock::new(
                            replay("test.private")?,
                            OpaqueFallback::Omit,
                        )?),
                    ],
                )?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    entry(
                        0x13,
                        Actor::Assistant,
                        vec![ContentBlock::ToolCall(ToolCallBlock::new(
                            call_id,
                            ToolName::new("read")?,
                            ToolExecutionOwner::Local,
                            ToolCallState::Requested,
                            correlation.clone(),
                            "{\"path\":\"seed.txt\"}",
                        )?)],
                    )?,
                    entry(
                        0x14,
                        Actor::Tool,
                        vec![ContentBlock::ToolResult(ToolResultBlock::new(
                            call_id,
                            ToolExecutionOwner::Local,
                            ToolResultKind::Success,
                            vec![ToolResultPart::Text(TextBlock::new("seed contents", None)?)],
                            correlation,
                        )?)],
                    )?,
                ],
            )?,
            HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![entry(
                    0x15,
                    Actor::Assistant,
                    vec![text("the seed file says hello")?],
                )?],
            )?,
        ])
    }

    /// `carried_segments` as a target with another account or model sees it.
    fn stripped_segments() -> TestResult<Vec<HistorySegment>> {
        let mut segments = carried_segments()?;
        segments[2] = HistorySegment::new(
            HistorySegmentKind::ReasoningReplay,
            vec![entry(
                0x12,
                Actor::Assistant,
                vec![
                    ContentBlock::Reasoning(ReasoningBlock::new(
                        ReasoningVisibility::Summary,
                        Some("look at the file first".to_owned()),
                        None,
                    )?),
                    text("cited seed.txt")?,
                ],
            )?],
        )?;
        segments[0] = HistorySegment::new(
            HistorySegmentKind::Compaction,
            vec![entry(
                0x10,
                Actor::Assistant,
                vec![ContentBlock::Compaction(CompactionBlock::new(
                    "[earlier context was natively compacted and cannot be carried to this binding]",
                )?)],
            )?],
        )?;
        Ok(segments)
    }

    /// Checks that the request history is `expected` followed only by the new
    /// prompt, comparing canonical JSON so a mismatch reads.
    fn assert_next_request_history(
        seen: &[HistorySegment],
        expected: &[HistorySegment],
        named_state: bool,
    ) -> TestResult {
        let (carried, new) = seen
            .split_at_checked(expected.len())
            .ok_or("history was cut")?;
        assert_eq!(
            new.len(),
            if named_state { 2 } else { 1 },
            "only the new prompt and expected state note follow the carried history"
        );
        if named_state {
            let text = serde_json::to_string(new)?;
            assert!(
                text.contains("<session_state>") && text.contains("answer: 8"),
                "{text}"
            );
        }
        assert!(serde_json::to_string(new)?.contains("continue"));
        assert_same_history(carried, expected)
    }

    /// Compares histories by their canonical JSON, so a mismatch reads.
    fn assert_same_history(seen: &[HistorySegment], expected: &[HistorySegment]) -> TestResult {
        let seen = serde_json::to_string_pretty(seen)?;
        let expected = serde_json::to_string_pretty(expected)?;
        if let Some((line, (seen, expected))) = seen
            .lines()
            .zip(expected.lines())
            .enumerate()
            .find(|(_, (seen, expected))| seen != expected)
        {
            return Err(format!("history differs at line {line}: {seen} != {expected}").into());
        }
        assert_eq!(seen.lines().count(), expected.lines().count());
        Ok(())
    }

    pub(super) fn account_reference(account: &[u8]) -> TestResult<String> {
        Ok(hex_lower(
            Digest::sha256(DigestDomain::ModelBinding, 1, &[account])?.bytes(),
        ))
    }

    /// Seeds a fresh SQLite session, prompts it once, and returns what the
    /// next model request saw as committed history plus the released head.
    async fn seed_and_prompt(
        directory: &Path,
        name: &str,
        history: PortableSessionHistory,
        descriptor: ResolvedModelDescriptor,
        account: &[u8],
    ) -> TestResult<(Vec<HistorySegment>, PathBuf, SessionLocator)> {
        let database = directory.join(format!("{name}.sqlite"));
        let sessions = sqlite_test_sessions(&database)?;
        let workspace = Arc::new(WorkspacePolicy::host(directory, ".")?);
        let (runtime, captured) = capturing_binding(workspace, descriptor, account)?;
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(
                CreateSessionRequest::new(
                    SessionOperationId::new(format!("create:{name}"))?,
                    runtime,
                )
                .with_history(history),
            )
            .await?;
        let result = session.agent().prompt("continue").await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
        let locator = session.release().await?;
        let seen = test_lock(&captured)
            .take()
            .ok_or("the next turn issued no model request")?;
        Ok((seen, database, locator))
    }

    #[tokio::test]
    async fn carried_history_round_trips_and_reaches_the_next_request() -> TestResult {
        let directory = tempfile::tempdir()?;
        let account = b"carry-account";
        let carried = PortableSessionHistory::new(
            carried_segments()?,
            account_reference(account)?,
            ModelId::new("test.model")?,
        )
        .with_named_state(BTreeMap::from([(
            "answer".into(),
            serde_json::json!({"n":42}),
        )]))?;
        let (seen, database, locator) =
            seed_and_prompt(directory.path(), "same", carried, descriptor()?, account).await?;
        assert_next_request_history(&seen, &carried_segments()?, true)?;

        let exported = sqlite_test_sessions(&database)?
            .export_history(locator)
            .await?;
        assert_eq!(exported.replay_account(), account_reference(account)?);
        assert_eq!(exported.replay_model().as_str(), "test.model");
        assert_eq!(
            exported.named_state()?["answer"],
            serde_json::json!({"n":42})
        );
        let segments = exported.segments();
        assert!(segments.len() > carried_segments()?.len());
        assert_same_history(&segments[..carried_segments()?.len()], &carried_segments()?)?;

        let (reimported, again_database, again_locator) = seed_and_prompt(
            directory.path(),
            "again",
            exported.clone(),
            descriptor()?,
            account,
        )
        .await?;
        assert_next_request_history(&reimported, exported.segments(), true)?;
        assert_eq!(
            sqlite_test_sessions(&again_database)?
                .export_history(again_locator)
                .await?
                .named_state()?,
            exported.named_state()?
        );
        Ok(())
    }

    /// A session one segment under the 4,096-segment checkpoint bound, with
    /// compaction disabled, refuses its next prompt before the prompt appends
    /// or any model request is prepared, and its history still exports whole.
    #[tokio::test]
    async fn a_session_at_the_segment_limit_refuses_and_still_exports() -> TestResult {
        let directory = tempfile::tempdir()?;
        let account = b"carry-account";
        let segments = (0..4_095_u128)
            .map(|index| {
                let (actor, kind) = if index % 2 == 0 {
                    (Actor::User, HistorySegmentKind::RecentIntent)
                } else {
                    (Actor::Assistant, HistorySegmentKind::Conversation)
                };
                Ok(HistorySegment::new(
                    kind,
                    vec![entry(
                        0x5e6_0000 + index,
                        actor,
                        vec![text(&format!("small turn {index}"))?],
                    )?],
                )?)
            })
            .collect::<TestResult<Vec<_>>>()?;
        let database = directory.path().join("segment-limit.sqlite");
        let sessions = sqlite_test_sessions(&database)?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let (runtime, captured) = capturing_binding(workspace, descriptor()?, account)?;
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(
                CreateSessionRequest::new(
                    SessionOperationId::new("create:segment-limit")?,
                    runtime,
                )
                .with_history(PortableSessionHistory::new(
                    segments.clone(),
                    account_reference(account)?,
                    ModelId::new("test.model")?,
                )),
            )
            .await?;
        let result = session.agent().prompt("refused").await?.result().await?;
        let TurnResultOutcome::Failed(error) = result.outcome() else {
            return Err(format!("expected the segment refusal: {:?}", result.outcome()).into());
        };
        assert_eq!(error.model_kind(), Some(ModelErrorKind::ContextLimit));
        assert!(
            error.message().contains("enable scheduled compaction"),
            "{error:?}"
        );
        assert!(test_lock(&captured).is_none());
        let locator = session.release().await?;
        let exported = sessions.export_history(locator).await?;
        assert_same_history(exported.segments(), &segments)?;
        Ok(())
    }

    /// A carried tool exchange is canonical history of the new session, so its
    /// call detail reads from there; an unknown id or another session's call
    /// is never answered from anywhere else.
    #[tokio::test]
    async fn call_detail_reads_only_the_addressed_sessions_canonical_history() -> TestResult {
        let directory = tempfile::tempdir()?;
        let account = b"carry-account";
        let carried = |segments: Vec<HistorySegment>| -> TestResult<PortableSessionHistory> {
            Ok(PortableSessionHistory::new(
                segments,
                account_reference(account)?,
                ModelId::new("test.model")?,
            ))
        };
        let (_, database, locator) = seed_and_prompt(
            directory.path(),
            "with-call",
            carried(carried_segments()?)?,
            descriptor()?,
            account,
        )
        .await?;
        let sessions = sqlite_test_sessions(&database)?;
        let call_id = CallId::try_from(Uuid::from_u128(0xca11))?;
        let SessionCallDetailOutcome::Found(detail) =
            sessions.call_detail(locator, call_id).await?
        else {
            return Err("carried call is canonical history of the new session".into());
        };
        assert_eq!(detail.call_id(), call_id);
        assert_eq!(detail.exposed_name().as_str(), "read");
        assert_eq!(detail.input().text(), "{\n  \"path\": \"seed.txt\"\n}");
        assert_eq!(detail.output().text(), "seed contents");
        assert!(!detail.input().truncated() && !detail.output().truncated());
        assert_eq!(
            sessions
                .call_detail(locator, CallId::try_from(Uuid::from_u128(0xdead))?)
                .await?,
            SessionCallDetailOutcome::NotInCanonicalHistory
        );

        let segments = carried_segments()?;
        let (_, other_database, other_locator) = seed_and_prompt(
            directory.path(),
            "without-call",
            carried(vec![segments[1].clone(), segments[4].clone()])?,
            descriptor()?,
            account,
        )
        .await?;
        let other = sqlite_test_sessions(&other_database)?;
        assert_eq!(
            other.call_detail(other_locator, call_id).await?,
            SessionCallDetailOutcome::NotInCanonicalHistory
        );
        assert!(other.call_detail(locator, call_id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn carried_replay_is_dropped_for_another_model_or_account() -> TestResult {
        let directory = tempfile::tempdir()?;
        let account = b"carry-account";
        let carried = || -> TestResult<PortableSessionHistory> {
            Ok(PortableSessionHistory::new(
                carried_segments()?,
                account_reference(account)?,
                ModelId::new("test.model")?,
            ))
        };
        let (other_model, _, _) = seed_and_prompt(
            directory.path(),
            "other-model",
            carried()?,
            descriptor_for("test.route", "test.other-model")?,
            account,
        )
        .await?;
        assert_next_request_history(&other_model, &stripped_segments()?, false)?;
        let (other_account, _, _) = seed_and_prompt(
            directory.path(),
            "other-account",
            carried()?,
            descriptor()?,
            b"another-account",
        )
        .await?;
        assert_next_request_history(&other_account, &stripped_segments()?, false)?;
        for history in [&other_model, &other_account] {
            let serialized = serde_json::to_string(history)?;
            assert!(!serialized.contains("opaque-compaction-ciphertext"));
            assert!(serialized.contains("earlier context was natively compacted"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_carried_history_is_refused_before_anything_is_created() -> TestResult {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("refused.sqlite");
        let sessions = sqlite_test_sessions(&database)?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let account = b"carry-account";
        let mut segments = carried_segments()?;
        let tool_exchange = segments.remove(3);
        segments.push(tool_exchange.clone());
        segments.push(tool_exchange);
        let error = sessions
            .create(
                CreateSessionRequest::new(
                    SessionOperationId::new("create:refused")?,
                    durable_completing_runtime_binding_for(workspace, descriptor()?, account)?,
                )
                .with_history(PortableSessionHistory::new(
                    segments,
                    account_reference(account)?,
                    ModelId::new("test.model")?,
                )),
            )
            .await
            .err()
            .ok_or("a duplicated carried history created a session")?;
        assert_eq!(error.kind(), AgentSessionsErrorKind::InvalidInput);
        Ok(())
    }
}

/// A recompiling fork whose only change is its tool set
/// is refused with the canonical-tool-authority refusal Plak maps to
/// "cannot fork: this session's tools changed", and nothing is published.
#[tokio::test]
async fn recompiling_fork_tool_change_refusal_names_canonical_tool_authority() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:recompiling-fork-tools")?,
            runtime_binding_with_registry(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
                ToolRegistryBuilder::default().freeze(),
            )?,
        ))
        .await?;
    let source = session.release().await?;
    let before = store.usage().await?;
    let refused = sessions
        .fork(ForkSessionRequest::recompiling(
            SessionOperationId::new("fork:recompiling-tools")?,
            source,
            runtime_binding_with_registry(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
                one_tool_registry()?,
            )?,
        ))
        .await
        .expect_err("a recompiling fork added a tool");
    assert_eq!(
        refused.kind(),
        AgentSessionsErrorKind::Revalidation,
        "{refused}"
    );
    assert!(
        refused
            .to_string()
            .contains("fork changed canonical tool authority"),
        "the tool-change refusal Plak maps for /fork is not what Plakous says: {refused}"
    );
    assert_eq!(store.usage().await?, before);
    Ok(())
}

/// The rebind identity a recompiling fork publishes under,
/// derived from the source manifest, is the identity a rebind request with
/// the fork builder's own target selectors names, so a
/// publication recovered either way has the same source and target.
#[tokio::test]
async fn recompiling_fork_source_derived_fork_identity_equals_builder_identity() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let instructed = |instructions: &str| {
        instructed_runtime_binding_for(
            Arc::clone(&workspace),
            descriptor()?,
            b"account-alpha",
            instructions,
        )
    };
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:recompiling-fork-identity")?,
            instructed("instructions as the session started")?,
        ))
        .await?;
    let outcome = session.agent().prompt("work").await?.result().await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let source = session.release().await?;
    let edited = instructed("instructions after the file was edited")?;
    let builder_target = edited.target_binding();
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::recompiling(
            SessionOperationId::new("fork:recompiling-identity")?,
            source,
            edited,
        ))
        .await?
    else {
        return Err("the fork did not land".into());
    };
    let RebindSessionOutcome::Rebound {
        source: recorded_source,
        target: recorded_target,
        ..
    } = sessions
        .rebind(
            RebindSessionRequest::recompiling_target(
                SessionOperationId::new("fork:recompiling-identity")?,
                source,
                builder_target,
                instructed("instructions after the file was edited")?,
            )
            .starting_line(),
        )
        .await?
    else {
        return Err("the fork's rebind identity differs from its builder's own target".into());
    };
    assert_eq!((recorded_source, recorded_target), (source, target));
    Ok(())
}

#[tokio::test]
async fn attached_context_status_uses_driver_authority_without_store_reads() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(CrashCutStore::observing(SqliteRowStore::open(
        &directory.path().join("context-status.sqlite3"),
        MemoryStoreLimits::default(),
    )?));
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:driver-context")?,
            durable_runtime_binding_for(workspace, descriptor()?, b"driver-context")?,
        ))
        .await?;
    let locator = session.locator();
    let before = store.branch_loads.load(Ordering::Acquire);
    let status = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:driver-context")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    assert!(matches!(
        status.kind(),
        SessionContextStatusKind::Available(_)
    ));
    let stale = SessionLocator::new(
        locator.session_id(),
        locator.branch_id(),
        CheckpointId::try_from(Uuid::from_u128(999))?,
    );
    let error = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:driver-context-stale")?,
            stale,
            ContextQuery::Current,
        ))
        .await
        .expect_err("driver must reject a stale locator");
    assert_eq!(error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(error.current_locator(), Some(locator));
    assert_eq!(
        store.branch_loads.load(Ordering::Acquire),
        before,
        "context status must not load or decode the canonical head"
    );
    session.release().await?;
    Ok(())
}

#[cfg(all(feature = "codex", feature = "grok", feature = "claude"))]
#[tokio::test]
async fn attached_context_status_qualifies_scheduled_compaction() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:lost-owner-context")?,
            runtime_binding_for(
                Arc::clone(&workspace),
                crate::test_model::with_shared_window_context_contract(
                    descriptor_without_context_contract("test.route", "test.model")?,
                    timestamp()?,
                    80,
                )?,
                b"lost-owner-context",
            )?,
        ))
        .await?;
    let locator = session.locator();
    let status = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:lost-owner-context")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    assert!(matches!(
        status.kind(),
        SessionContextStatusKind::Available(_)
    ));
    let pending = "pending after suspend";
    let preflight = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("status:pending-after-suspend")?,
            locator,
            ContextQuery::WithPendingUserInput(pending.to_owned().into()),
        ))
        .await?;
    assert!(
        matches!(preflight.kind(), SessionContextStatusKind::Available(status)
                if matches!(status.kind(), ContextStatusKind::WouldOverflow(_) | ContextStatusKind::ProtectedOverflow(_)))
    );
    let outcome = sessions
        .compact(
            CompactSessionRequest::new(
                SessionOperationId::new("compact:after-suspend")?,
                locator,
                CompactReason::Scheduled,
                compaction_runtime_binding_for(
                    workspace,
                    crate::test_model::with_shared_window_context_contract(
                        descriptor_without_context_contract("test.route", "test.model")?,
                        timestamp()?,
                        80,
                    )?,
                    b"lost-owner-context",
                    LocalDurabilityDisposition::Ephemeral,
                )?,
            )
            .with_pending_user_input(pending.to_owned().into()),
        )
        .await?;
    assert!(matches!(
        outcome,
        CompactSessionOutcome::NoEligibleRange { .. }
    ));
    session.release().await?;
    Ok(())
}
