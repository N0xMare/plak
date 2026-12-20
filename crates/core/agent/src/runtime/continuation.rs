//! Persisted continuation codecs and exact runtime reconstruction.

mod decode;
pub(super) use decode::{decision_frame, decode_restored_continuation};
mod validate;
pub(super) use validate::previous_response;
#[cfg(test)]
pub(super) use validate::previous_response_metadata;
pub(in crate::runtime) use validate::restore_frame_plan;
mod rehydrate;
pub(super) use rehydrate::reconstruct_persisted_tools;
pub(super) use rehydrate::rehydrate_runtime_indexes;
pub(super) use rehydrate::runtime_revalidation_witness;
pub(super) use rehydrate::terminal_record_at_checkpoint;
pub(super) use rehydrate::terminal_record_for_command;

use crate::runtime::config::{AgentConfig, RUNTIME_COMPONENT_CODEC_REVISION};
use crate::runtime::control::{actor_command_effect, control_error_from_durable};
use crate::runtime::operation_record::{RoundDecision, TurnBudgets, provider_outcome};
use crate::runtime::terminal::{DurableTerminalResultRecord, TerminalRecordRejection};
use crate::runtime::{CommandLedgerEntry, OperationId, ToolPresentation};
use crate::tool_runtime::ToolRuntime;
use crate::{
    ActorCommandEffect, AgentError, AgentErrorKind, BindingReference, CommandAck, CommandId,
    DriverState, DurableCommandDisposition, DurableCommandRecord, DurableOperationKind,
    EffectDecisionRef, ProfileError, ReconstructiveComponent, RecoveryAction, RuntimeComponentKind,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeRevalidationWitness, RuntimeWorkingRoot,
    SessionStoreError, TurnUsage, WorkingRecoveryPhase,
};
use plakous_model::{
    Actor, AttemptId, CompiledProviderConfiguration, ConversationItem, Digest, DigestDomain,
    EntryId, LanguageModel, ModelOperationRoot, ModelRequest, ModelResponse, Provenance,
    RuntimeModelAuthority, Timestamp, ToolCallBlock, TurnId, ValidatedRequestPlan,
    WorkingProjection,
};
use plakous_tools::{
    FrozenToolExposureDescriptor, FrozenToolProjectionDescriptorV2, FrozenToolRegistry,
    FrozenToolRegistryDescriptor, TOOL_EXPOSURE_DESCRIPTOR_CODEC_REVISION,
    TOOL_EXPOSURE_DESCRIPTOR_V2_CODEC_REVISION, TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION,
    TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION, ToolBindingError, ToolExecutorBindings,
    WorkspacePolicy,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
pub(super) mod command_feed;

pub(super) fn runtime_component(
    kind: RuntimeComponentKind,
    bytes: Vec<u8>,
) -> Result<ReconstructiveComponent, AgentError> {
    ReconstructiveComponent::new(kind, RUNTIME_COMPONENT_CODEC_REVISION, bytes)
        .map_err(runtime_manifest_error)
}

pub(super) fn runtime_component_revision(
    kind: RuntimeComponentKind,
    revision: u32,
    bytes: Vec<u8>,
) -> Result<ReconstructiveComponent, AgentError> {
    ReconstructiveComponent::new(kind, revision, bytes).map_err(runtime_manifest_error)
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "map_err supplies the owned semantic validation failure"
)]
pub(super) fn tool_descriptor_error(error: plakous_tools::ToolDescriptorError) -> AgentError {
    AgentError::new(
        AgentErrorKind::InvalidInput,
        format!("tool semantics are not reconstruction-complete: {error}"),
    )
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "map_err supplies the owned semantic validation failure"
)]
pub(super) fn runtime_manifest_error(error: crate::StateError) -> AgentError {
    AgentError::new(
        AgentErrorKind::Internal,
        format!("runtime state construction or validation failed: {error}"),
    )
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "map_err supplies the owned rehydration failure"
)]
pub(super) fn runtime_rehydration_error(error: crate::RuntimeRehydrationError) -> AgentError {
    // An account, profile or admission mismatch is a revalidation failure of
    // the caller's binding. Everything else means this build cannot read or
    // rebuild what an earlier build stored.
    let mismatch = matches!(
        error,
        crate::RuntimeRehydrationError::Revalidation(
            crate::manifest::RevalidationError::BindingMismatch,
        )
    );
    let kind = if mismatch {
        AgentErrorKind::InvalidInput
    } else {
        AgentErrorKind::IncompatibleSession
    };
    // The typed source names the exact recovery scope, binding, or manifest
    // fact that did not revalidate; without it a reopen refusal is undiagnosable.
    let refusal = AgentError::new(
        kind,
        format!("runtime checkpoint recovery scope or revalidation failed: {error}"),
    );
    if mismatch {
        refusal.with_binding_mismatch()
    } else {
        refusal
    }
}

pub(super) fn profile_construction_error(error: &ProfileError) -> AgentError {
    let failure = AgentError::new(
        AgentErrorKind::InvalidInput,
        format!("harness profile construction failed: {error}"),
    );
    match error {
        ProfileError::PlanModelBindingMismatch { change } => {
            failure.with_binding_change(change.clone())
        }
        _ => failure,
    }
}

impl From<&BindingReference> for ContinuationBindingReference {
    fn from(reference: &BindingReference) -> Self {
        Self {
            authority: reference.authority().to_owned(),
            subject: reference.subject().to_owned(),
            revision: reference.revision(),
        }
    }
}

impl DurableAgentConfig {
    pub(super) fn from_config(config: AgentConfig) -> Result<Self, AgentError> {
        fn nanos(value: Duration) -> Result<u64, AgentError> {
            u64::try_from(value.as_nanos()).map_err(|_| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "runtime duration exceeded the continuation codec bound",
                )
            })
        }
        Ok(Self {
            prompt_queue_capacity: config.prompt_queue_capacity,
            control_queue_capacity: config.control_queue_capacity,
            steering_queue_capacity: config.steering_queue_capacity,
            follow_up_queue_capacity: config.follow_up_queue_capacity,
            event_capacity: config.event_capacity,
            event_byte_capacity: config.event_byte_capacity,
            max_event_subscribers: config.max_event_subscribers,
            tool_progress_capacity: config.tool_progress_capacity,
            effect_decision_timeout_nanos: nanos(config.effect_decision_timeout)?,
            model_cleanup_timeout_nanos: nanos(config.model_cleanup_timeout)?,
            model_operation_timeout_nanos: nanos(config.model_operation_timeout)?,
        })
    }
}

/// The only serialized program counter the driver restores.
///
/// This is semantic data at the clean pre-dispatch decision barrier, not a
/// serialized Rust future or task stack.  Keeping the variant closed makes a
/// new suspension point an explicit runtime/codec decision.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime) enum RuntimeContinuation {
    AwaitEffectDecisionV1(Box<AwaitEffectDecisionV1>),
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct AwaitEffectDecisionV1 {
    pub(in crate::runtime) root: ContinuationRoot,
    pub(in crate::runtime) config: DurableAgentConfig,
    pub(in crate::runtime) budgets: TurnBudgets,
    pub(in crate::runtime) usage: TurnUsage,
    pub(in crate::runtime) context_anchor: Option<plakous_model::ContextAnchor>,
    pub(in crate::runtime) request_anchor: Option<Digest>,
    pub(in crate::runtime) attempt_id: AttemptId,
    pub(in crate::runtime) provider_operation: OperationId,
    // The paused round's request is rebuilt from the checkpoint the frame
    // pauses at, and its response read from the attempt that holds it: the
    // frame keeps only what neither records.
    pub(in crate::runtime) request_metadata: plakous_model::RequestMetadata,
    pub(in crate::runtime) provider_plan_digest: Digest,
    pub(in crate::runtime) working: WorkingProjection,
    pub(in crate::runtime) steering: Vec<ContinuationSteering>,
    pub(in crate::runtime) slots: Vec<ContinuationToolSlot>,
    pub(in crate::runtime) pending_index: u32,
    pub(in crate::runtime) decision_operation: OperationId,
    pub(in crate::runtime) decision: EffectDecisionRef,
    pub(in crate::runtime) decision_prompt: String,
    pub(in crate::runtime) decision_expires_at: Timestamp,
    pub(in crate::runtime) observation_budget:
        crate::runtime::observation::budget::ObservationBudget,
    pub(in crate::runtime) model_admission_reference: ContinuationBindingReference,
    pub(in crate::runtime) policy_reference: ContinuationBindingReference,
}

impl AwaitEffectDecisionV1 {
    /// The request the paused round sent: the checkpoint's stable prefix and
    /// committed conversation, which a decision barrier leaves unchanged,
    /// under the frame's request metadata. Its plan digest is checked by
    /// [`restore_frame_plan`].
    pub(in crate::runtime) fn provider_request(
        &self,
        manifest: &DriverState,
    ) -> Result<ModelRequest, AgentError> {
        ModelRequest::from_parts(
            manifest.canonical().stable_prefix().clone(),
            manifest.canonical().projection(),
            self.request_metadata,
        )
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))
    }

    /// The response the paused round received, as its attempt recorded it.
    pub(in crate::runtime) fn provider_response(
        &self,
        manifest: &DriverState,
    ) -> Result<ModelResponse, AgentError> {
        manifest
            .ledger()
            .operation(self.provider_operation.0)
            .and_then(provider_outcome)
            .and_then(|outcome| outcome.response().cloned())
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ContinuationRoot {
    pub(in crate::runtime) command_id: String,
    pub(in crate::runtime) turn_id: TurnId,
    pub(in crate::runtime) follow_up: bool,
    pub(in crate::runtime) operation_id: OperationId,
    pub(in crate::runtime) binding: Digest,
    /// The round cap the turn was admitted under; see `PromptCommand`.
    pub(in crate::runtime) max_model_rounds: usize,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ContinuationSteering {
    pub(in crate::runtime) content: Vec<plakous_model::ContentBlock>,
    pub(in crate::runtime) operation_id: OperationId,
}

#[derive(Clone, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ContinuationBindingReference {
    authority: String,
    subject: String,
    revision: u64,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime) enum ContinuationToolSlot {
    Completed {
        call: ToolCallBlock,
        result_entry_id: EntryId,
        item: ConversationItem,
        operation_id: OperationId,
    },
    PendingDecision {
        call: ToolCallBlock,
        result_entry_id: EntryId,
        binding_digest: Digest,
    },
    NotAdmitted {
        call: ToolCallBlock,
        result_entry_id: EntryId,
    },
}

impl ContinuationToolSlot {
    pub(in crate::runtime) const fn call(&self) -> &ToolCallBlock {
        match self {
            Self::Completed { call, .. }
            | Self::PendingDecision { call, .. }
            | Self::NotAdmitted { call, .. } => call,
        }
    }

    pub(in crate::runtime) const fn result_entry_id(&self) -> EntryId {
        match self {
            Self::Completed {
                result_entry_id, ..
            }
            | Self::PendingDecision {
                result_entry_id, ..
            }
            | Self::NotAdmitted {
                result_entry_id, ..
            } => *result_entry_id,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime) struct DurableAgentConfig {
    prompt_queue_capacity: usize,
    control_queue_capacity: usize,
    steering_queue_capacity: usize,
    follow_up_queue_capacity: usize,
    event_capacity: usize,
    event_byte_capacity: usize,
    max_event_subscribers: usize,
    tool_progress_capacity: usize,
    effect_decision_timeout_nanos: u64,
    model_cleanup_timeout_nanos: u64,
    model_operation_timeout_nanos: u64,
}

pub(in crate::runtime) struct ToolBatchContinuation<'a> {
    pub(in crate::runtime) provider_operation: OperationId,
    pub(in crate::runtime) provider_plan: &'a ValidatedRequestPlan,
    pub(in crate::runtime) calls: &'a [ToolCallBlock],
    pub(in crate::runtime) result_entry_ids: &'a [EntryId],
    pub(in crate::runtime) items: &'a [Option<ConversationItem>],
    pub(in crate::runtime) operations: &'a [OperationId],
    pub(in crate::runtime) source_index: usize,
}
