#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit test assertions"
)]

// Scripted models use opaque image bytes; decoder behavior has its own tests.
pub(in crate::runtime) struct FixtureImageNormalizer;

impl plakous_tools::ImageNormalizer for FixtureImageNormalizer {
    fn normalize(
        &self,
        bytes: &[u8],
    ) -> Result<plakous_tools::PreparedImage, plakous_tools::ImageNormalizationError> {
        Ok(plakous_tools::PreparedImage::new(
            "image/png",
            bytes.to_vec(),
        ))
    }
}

mod admission_occupancy;
mod admitted_round;
#[path = "../artifact_prefix_tests.rs"]
mod artifact_prefix_tests;
mod cancel_ack;
mod cancelled_steer;
mod clip_budget;
#[path = "../command_ack_tests.rs"]
mod command_ack_tests;
mod command_feed_open;
#[path = "../command_retention_tests.rs"]
mod command_retention;
#[path = "../content_filter_tests.rs"]
mod content_filter_tests;
mod driver_live_paths;
mod driver_reliability;
#[path = "../feed_fact_tests.rs"]
mod feed_fact_tests;
#[path = "../finalization_artifact_tests.rs"]
mod finalization_artifact_tests;
#[path = "../idle_retention_tests.rs"]
mod idle_retention;
mod jobs;
#[path = "../landed_round_abandonment_tests.rs"]
pub(super) mod landed_round_abandonment;
#[cfg(feature = "test-hooks")]
mod ledger_retirement;
mod long_turn_compaction;
mod native_anchor_tests;
mod native_prefix_compaction;
mod native_successor;
mod observation_budget;
mod observation_masking;
mod placement_hold;
mod process_notices;
#[path = "../provider_outcome_tests.rs"]
mod provider_outcome_tests;
mod relay_recovery;
#[path = "../reresolution_tests.rs"]
mod reresolution_tests;
mod residency;
mod round_limit;
mod saturated_retask;
mod scheduling_diagnostics;
mod storage_outage;
mod store_growth;
mod terminal_enrichment;
#[path = "../workflow_closure_tests.rs"]
mod workflow_closure_tests;

mod capacity_fence;
mod capacity_replacement;
mod checkpoint_fixtures;
mod compaction_admission;
mod compaction_failure;
mod compaction_instruction;
mod continuation_reopen;
mod credential_wait;
mod descriptor_fixtures;
mod dispatch_fence;
mod dispatch_parking;
mod fence_compaction;
mod ledger_helpers;
mod line_owner;
mod live_abandon;
mod model_fixtures;
mod pending_decisions;
mod placeholders;
mod provenance;
mod record_tests;
mod reopen;
#[cfg(feature = "test-hooks")]
mod restored_decisions;
mod seeded_history;
mod segment_pressure;
mod session_update;
mod store_fixtures;
mod telemetry;
mod terminal_publication;
mod turn_fence_workflow;
mod working_prune;

use crate::manifest::RuntimeCompactionStrategy;
use crate::profile::{
    CachePreferenceStrategy, ContinuationPreferenceStrategy, HarnessProfileId,
    HarnessProfileProvenance, HarnessProfileSpecBuilder, InstructionCompositionStrategy,
    ProfileSemanticVersion, ReasoningPreferenceStrategy, ToolExposureStrategy,
};
use crate::runtime::LedgerOperation;
use crate::runtime::admission::{
    SealedRuntimeAdmission, sealed_runtime_admission, validate_configuration_runtime_authority,
};
use crate::runtime::build::{
    compile_explicit_runtime_profile, resolve_construction_harness_plan,
    validate_reopened_projection,
};
use crate::runtime::checkpoint::identity::deterministic_checkpoint_id;
use crate::runtime::compaction::DurableCompactionIdentity;
use crate::runtime::compaction::fold::compaction_summary_segment;
use crate::runtime::compaction::record::compaction_attempt_id;
use crate::runtime::compaction::request::{
    compaction_runtime_matches_source_operation, harness_compaction_prefix,
    native_compaction_facet_enrolled,
};
use crate::runtime::config::{AgentConfig, AgentRequestPolicy};
use crate::runtime::continuation::{
    decode_restored_continuation, previous_response_metadata, runtime_revalidation_witness,
    terminal_record_at_checkpoint, terminal_record_for_command,
};
use crate::runtime::control::run_environment;
use crate::runtime::durable::DecodedCompactionWorkflow;
use crate::runtime::durable::bootstrap::{lowercase_hex, prepare_durable_genesis};
use crate::runtime::durable::workflow_closure::{
    decode_compaction_operations, decode_paid_compaction_operations,
};
use crate::runtime::durable::{
    DurableGenesisIdentities, DurableRuntimeOpen, DurableSessionAddress, DurableSessionRuntime,
};
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::AttemptFold;
use crate::runtime::operation_record::typed::{
    CommandOp, CommandPhase, CommandReport, Operation, Phase, PhaseKind, Request,
};
use crate::runtime::operation_record::{working_lifecycle, working_lifecycle_for_root};
use crate::runtime::terminal::DurableTerminalResultRecord;
use crate::runtime::terminal::{
    DurableAgentError, DurableSessionStoreError, DurableTerminalOutcome,
    PendingTerminalResultRecord, TERMINAL_RESULT_RECORD_VERSION, TerminalRecordRejection,
    decode_terminal_result_record, finalized_operation_evidence, lock_mutex,
    read_terminal_result_record, tool_error_kind_from_durable,
};
use crate::runtime::{
    Agent, AgentBuilder, DurableActorCommandEffect, OperationId, ToolPresentation, TurnResult,
    TurnResultOutcome,
};
use crate::session::{StoreAdmission, StoreCapacityBound, StoreInvalidReason};
use crate::tool_runtime::ToolRuntime;
use crate::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason, AgentError,
    AgentErrorKind, AgentEventKind, AgentSessionEndpointError, BranchRevision, CancellationStatus,
    CheckpointId, CommandAck, CommandAckDisposition, CommandId, CompactionEventOutcome,
    CompactionEventReason, ControlError, ControlErrorKind, DriverState, DurabilityAttemptKind,
    DurabilityAttemptOutcome, DurableCommandDisposition, DurableCommandRecord,
    DurableOperationKind, EffectDecisionStatus, ResumeOutcome, RowStore, RuntimeCanonicalState,
    RuntimeDurability, RuntimeLifecycle, RuntimeOperationLedger, RuntimeRehydration,
    RuntimeRevalidationWitness, RuntimeTopology, RuntimeWorkingRoot, SessionStoreError,
    TelemetryEmitter, TelemetryObservation, TelemetryObservationKind, TelemetrySink,
    TelemetrySinkError, TelemetryTerminalStatus, TurnCommand, TurnEvents, TurnUsage, ViewError,
    ViewRequest, WorkingRecoveryPhase,
};
use futures_util::StreamExt;
use plakous::tools::ProcessSessionTools;
use plakous_model::{
    Actor, AttemptId, BlockStart, BlockStarted, BranchId, CachePolicy, CallId, CancellationToken,
    CanonicalHistory, Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate,
    CapacityRule, CompactionBlock, CompiledProviderConfiguration, ConfiguredLanguageModel,
    ConfiguredTool, ContentBlock, ContextContract, ContextEvidenceSource, ConversationItem,
    ConversationView, CountCertificateKind, CountObservation, CredentialSelectionId, Digest,
    DigestDomain, EffectiveProviderConfiguration, EffectiveProviderConfigurationId, EntryId,
    EvidenceFreshness, FactProvenance, FactSource, FamilyPolicyEnvelope, FeatureSupport,
    FinishDetails, FinishReason, FixedClock, GenerationLimits, HistorySegment, HistorySegmentKind,
    LanguageModel, LocalDurabilityDisposition, MeasurementCertificate, ModelAdapterProfileId,
    ModelCacheAffinity, ModelError, ModelErrorKind, ModelEvent, ModelFamilyId, ModelId,
    ModelImplementationIdentity, ModelOperationRoot, ModelPreparationContext,
    ModelPreparationError, ModelPreparationErrorKind, ModelRequest, ModelResponse, ModelStream,
    NamespaceId, NativeOptions, OutputBoundDisposition, OutputLocation, OutputPolicy,
    ParallelToolDisposition, PreparedCacheUse, PreparedCallError, PreparedCallRecord,
    PreparedModelCall, PreparedModelProjection, PreparedOutputLimit, PreparedTokenProjection,
    ProtocolId, Provenance, ProviderAuthorityClassId, ProviderBehaviorConfiguration,
    ProviderProfileRevisionId, ProviderRouteSelection, ProviderSemanticEvidence, ProviderState,
    ProviderStorageDisposition, ReasoningBlock, ReasoningEffort, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningPolicy, ReasoningSummaryDisposition, ReasoningVisibility,
    ReplayDisposition, RequestMetadata, ResolvedModelDescriptor, ResolvedProviderAuthorityBinding,
    ResponseStarted, ResponseStateDisposition, RetentionDisposition, RouteId, RunId,
    RuntimeModelAuthority, RuntimeModelAuthorityOperation, SelectedProviderConfiguration,
    SequenceIdGenerator, SessionId, StableRequestPrefix, Support, SystemIdGenerator, TextBlock,
    TextDelta, Timestamp, ToolCallBlock, ToolCallState, ToolChoice, ToolConcurrency,
    ToolCorrelation, ToolDefinition, ToolEffect, ToolExecutionOwner, ToolInputContract, ToolName,
    ToolOutputContract, ToolResultBlock, ToolResultKind, ToolResultPart, TurnId, TurnPosition,
    Usage, UsageUpdate, ValidatedRequestPlan, WorkingProjection,
};
use plakous_tools::{
    AlwaysAllowPolicy, EffectDecisionAuditId, EffectDecisionPrompt, ExecutionEnvironment,
    ExecutionEnvironmentConfig, ExecutionEnvironmentScope, FrozenToolProjectionDescriptorV2,
    FrozenToolRegistry, FrozenToolRegistryDescriptor, PROCESS_SESSION_CAPABILITY_NAME,
    ProjectionCandidateAdmission, ProviderModelProjectionIdentityV2, RegisteredToolId,
    ToolExecutorBindings, ToolExecutorBindingsBuilder, ToolExecutorId, ToolInvocation,
    ToolInvocationRequest, ToolOutcome, ToolOutcomeKind, ToolPolicy, ToolPolicyDecision,
    ToolPolicyDenial, ToolPolicyFuture, ToolPolicyRequest, ToolPolicyRevision, ToolProjectionMap,
    ToolRegistration, ToolRegistryBuilder, ToolRuntimeError, ToolRuntimeErrorKind, WorkspacePolicy,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

use checkpoint_fixtures::*;
use compaction_admission::*;
use descriptor_fixtures::*;
use fence_compaction::*;
use ledger_helpers::*;
use model_fixtures::*;
use pending_decisions::*;
use placeholders::*;
use provenance::*;
use reopen::*;
use session_update::*;

pub(in crate::runtime) fn execution_value_fixture(
    registry: FrozenToolRegistry,
    workspace: Arc<WorkspacePolicy>,
) -> TestResult<crate::runtime::PreparedAgent> {
    let model = artifact_test_model(0, 94_300)?;
    let configured = configured_test_model(
        model.clone(),
        model.descriptor.clone(),
        model.authority.clone(),
        &registry,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    Ok(crate::runtime::PreparedAgent::new(
        AgentBuilder::new(configured, registry, workspace)
            .request_policy(AgentRequestPolicy::new(
                GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
                ReasoningPolicy::Disabled,
            ))
            .tool_policy(Arc::new(AlwaysAllowPolicy))
            .identity_sources(
                Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
                Arc::new(SystemIdGenerator),
            ),
    )?)
}
/// The operation records of a durable turn parked at an effect decision: a
/// real prepared call and a real decision frame, for tests outside this
/// module. Its ids are sequential, its clock fixed and it has no workspace
/// path. Its runner reports linux and a fixed identity for the root, which
/// the environment digest and so the decision's binding hash, so the
/// records are the same bytes on every run and machine.
pub(in crate::runtime) async fn decision_turn_records() -> TestResult<Vec<LedgerOperation>> {
    // The decision pauses before the tool runs, so it needs no workspace.
    let workspace = Arc::new(WorkspacePolicy::without_workspace());
    // The frozen row includes provider usage. Script that observation rather
    // than deriving it from the host's in-memory history layout.
    let descriptor = placeholder_test_descriptor(1_000_000, false)?;
    let model = ArtifactModel::new(
        descriptor.clone(),
        artifact_authority(&descriptor, 1)?,
        0,
        9_960,
        false,
    )
    .with_scripted_tool_calls([(0, "probe", "{}".to_owned())])
    .with_context_tokens_from_prepare(0, 179);
    let (builder, _) = placeholder_builder(
        workspace,
        descriptor,
        &[100],
        LocalDurabilityDisposition::DurableRequired,
        Arc::new(model),
    )?;
    let mut descriptor =
        serde_json::to_value(plakous_tools::ExecutionBackendDescriptor::local_runner())?;
    // A runner backend names a remote runner, never the local one.
    descriptor["runner_id"] = "fixture".into();
    descriptor["operating_system"] = "linux".into();
    descriptor["path_format"] = "UnixUtf8".into();
    descriptor["containment"]["filesystem"] = "LinuxDescriptorRelativeNoFollow".into();
    let runner =
        plakous_tools::internal::runner::RunnerBackend::new(descriptor, Arc::new(FixedRootLink))?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = sessions
        .create(
            "create:decision-turn-records",
            builder
                .with_runner_backend(Arc::new(runner))
                .tool_policy(Arc::new(RestoreDecisionPolicy::new()?))
                .identity_sources(
                    Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
                    Arc::new(SequenceIdGenerator::new(
                        (1..=4_096).map(|n| uuid::Uuid::from_u128(0x0dec_0000_0000 + n)),
                    )?),
                )
                .event_identity_source(Arc::new(SequenceIdGenerator::new(
                    (1..=4_096).map(|n| uuid::Uuid::from_u128(0x0e7e_0000_0000 + n)),
                )?)),
        )
        .await?;
    let _turn = agent.prompt("ask for a decision").await?;
    let records = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let checkpoint = agent.checkpoint();
            if matches!(
                checkpoint.lifecycle(),
                RuntimeLifecycle::Working {
                    recovery_phase: WorkingRecoveryPhase::EffectDecision,
                    ..
                }
            ) {
                break checkpoint
                    .ledger()
                    .operations()
                    .into_iter()
                    .cloned()
                    .collect();
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    agent.abort_driver_for_test();
    Ok(records)
}

/// A runner with no jobs that answers the root's filesystem identity with
/// fixed numbers and serves the other workspace probes from this machine.
struct FixedRootLink;

impl plakous_tools::internal::runner::RunnerLink for FixedRootLink {
    fn call(
        &self,
        call: plakous_tools::internal::runner::RunnerCall,
    ) -> plakous_tools::internal::runner::RunnerCallFuture {
        use plakous_tools::internal::runner::{RunnerFailure, RunnerVerb, serve_probe};
        // A turn start reads the line's jobs: there are none.
        if call.verb() == RunnerVerb::JobsSnapshot {
            return Box::pin(std::future::ready(Ok(
                serde_json::json!({"instance": "fixture", "jobs": []}),
            )));
        }
        if call.verb() != RunnerVerb::ProbeWorkspace {
            return Box::pin(std::future::ready(Err(RunnerFailure::Unavailable(
                "fixed root".to_owned(),
            ))));
        }
        if call.payload()["op"] == "filesystem_identity" {
            return Box::pin(std::future::ready(Ok(
                serde_json::json!({"device": 1, "inode": 2}),
            )));
        }
        let served = serve_probe(call.payload().clone(), &|_| true);
        Box::pin(async move { served.await.map_err(|_| RunnerFailure::Unsupported) })
    }
}

pub(in crate::runtime) use store_fixtures::reopened_state_equals_the_live_state;
use store_fixtures::*;
use telemetry::*;

pub(super) use session_update::SessionUpdateFixtureMode;

/// The unified coding surface's projection over `registry` for `target`.
fn coding_projection(
    registry: FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
) -> Result<ToolProjectionMap, ToolRuntimeError> {
    Ok(plakous::tools::compile_surface(
        plakous_tools::JobConfig::default(),
        plakous::tools::CodingRole::Mutate,
        registry,
        target,
        &[],
    )?
    .into_projection())
}

/// The process menu's projection over `registry` for `target`.
fn process_projection(
    registry: FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
    job_config: plakous_tools::JobConfig,
) -> Result<ToolProjectionMap, ToolRuntimeError> {
    let packs: Vec<Arc<dyn plakous_tools::ToolPack>> = vec![Arc::new(
        plakous::tools::ProcessToolPack::menu_only(job_config),
    )];
    Ok(plakous_tools::compile_over(&packs, registry, target)?.into_projection())
}
