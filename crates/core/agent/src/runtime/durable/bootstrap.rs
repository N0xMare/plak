//! Exact row reads, runtime admission and deterministic genesis identities.

use super::branch::session_operation_uuid;
use super::{
    DurableGenesisIdentities, DurableRuntimeOpen, DurableSessionAddress, DurableSessionRuntime,
};
use crate::manifest::{LineJobTerminal, holds_retired_composition, require_recoverable};
use crate::runtime::admission::SealedRuntimeAdmission;
use crate::runtime::build::{
    construction_tool_presentation, initial_memory_checkpoint, resolve_construction_harness_plan,
    stable_prefix_from_effective_configuration,
};
use crate::runtime::checkpoint::io::{StoreCallError, StorePhase, store_call};
use crate::runtime::checkpoint::owner::DurableBranchFacts;
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::control::run_environment;
use crate::runtime::{
    AgentBuilder, DEFAULT_STORE_CLEANUP_TIMEOUT, DEFAULT_STORE_OPERATION_TIMEOUT,
    DurableRuntimeBootstrap, StoreTimeouts,
};
use crate::session::rows::{Head, SessionState};
use crate::tool_runtime::ToolRuntime;
use crate::{
    AgentError, AgentErrorKind, CheckpointId, DriverState, RuntimeDurability, SessionStoreError,
};
use plakous_model::{BranchId, CanonicalHistory, RunId, SessionId};
use std::fmt;
use std::sync::Arc;

impl Default for StoreTimeouts {
    fn default() -> Self {
        Self {
            operation: DEFAULT_STORE_OPERATION_TIMEOUT,
            cleanup: DEFAULT_STORE_CLEANUP_TIMEOUT,
        }
    }
}

impl DurableSessionAddress {
    /// Creates an exact session, branch, and immutable-checkpoint address.
    #[must_use]
    pub const fn new(
        session_id: SessionId,
        branch_id: BranchId,
        checkpoint_id: CheckpointId,
    ) -> Self {
        Self {
            session_id,
            branch_id,
            checkpoint_id,
        }
    }

    /// Returns the session identity.
    #[must_use]
    pub const fn session_id(self) -> SessionId {
        self.session_id
    }

    /// Returns the independent branch identity.
    #[must_use]
    pub const fn branch_id(self) -> BranchId {
        self.branch_id
    }

    /// Returns the exact immutable checkpoint identity.
    #[must_use]
    pub const fn checkpoint_id(self) -> CheckpointId {
        self.checkpoint_id
    }
}

impl fmt::Debug for DurableRuntimeOpen {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Opened(agent) => formatter
                .debug_tuple("Opened")
                .field(&agent.checkpoint().id())
                .finish(),
            Self::RestoredWorking { agent, turn } => formatter
                .debug_struct("RestoredWorking")
                .field("checkpoint", &agent.checkpoint().id())
                .field("turn_id", &turn.turn_id())
                .finish(),
            Self::RecoveryRequired { address, .. } => formatter
                .debug_struct("RecoveryRequired")
                .field("address", address)
                .finish(),
        }
    }
}

impl fmt::Debug for DurableRuntimeBootstrap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DurableRuntimeBootstrap")
            .field("checkpoint", &self.checkpoint.id())
            .field("inspection", &self.inspection)
            .finish_non_exhaustive()
    }
}

pub(super) struct LoadedSession {
    pub(super) checkpoint: DriverState,
    pub(super) head: Head,
    pub(super) tail: crate::feed::FeedSeq,
    pub(super) line_terminals: Vec<LineJobTerminal>,
}

impl DurableSessionRuntime {
    pub(super) async fn load_exact(
        &self,
        address: DurableSessionAddress,
    ) -> Result<LoadedSession, AgentError> {
        let rows = store_call(
            StorePhase::LoadBranch,
            self.store_timeouts.operation,
            self.store.open(address.session_id),
        )
        .await
        .map_err(StoreCallError::into_agent)?;
        let session = &rows.session;
        if session.state != SessionState::Live
            || session.session != address.session_id
            || session.branch != address.branch_id
            || session.head.checkpoint != address.checkpoint_id
            || session.durability != self.durability
        {
            return Err(AgentError::new(
                AgentErrorKind::Session,
                "durable session address does not name the exact current checkpoint",
            ));
        }
        let checkpoint = DriverState::from_rows(&rows)?;
        let line_terminals = rows
            .jobs
            .iter()
            .filter_map(|row| row.terminal.as_deref().map(|bytes| (row.job, bytes)))
            .map(|(job, bytes)| {
                let terminal = LineJobTerminal::decode(bytes).map_err(runtime_manifest_error)?;
                if terminal.number != job
                    || !checkpoint.jobs().rows().iter().any(|row| {
                        row.number == job
                            && row.session_id == terminal.session_id
                            && row.owner_generation == terminal.owner_generation
                    })
                {
                    return Err(AgentError::from_store(SessionStoreError::corrupt()));
                }
                Ok(terminal)
            })
            .collect::<Result<_, _>>()?;
        Ok(LoadedSession {
            checkpoint,
            head: session.head,
            tail: session.feed.tail(),
            line_terminals,
        })
    }

    pub(super) fn bootstrap(
        &self,
        loaded: LoadedSession,
        admission: SealedRuntimeAdmission,
        inspection: bool,
    ) -> Result<DurableRuntimeBootstrap, AgentError> {
        if holds_retired_composition(&loaded.checkpoint) {
            return Err(AgentError::new(
                AgentErrorKind::IncompatibleSession,
                "durable checkpoint names a retired local-composition tool mode; the session \
                 stays readable but cannot resume",
            ));
        }
        require_recoverable(&loaded.checkpoint).map_err(|_| {
            AgentError::new(
                AgentErrorKind::IncompatibleSession,
                "durable checkpoint recovery scope is not recoverable by this build",
            )
        })?;
        Ok(DurableRuntimeBootstrap {
            checkpoint: Arc::new(loaded.checkpoint),
            branch: DurableBranchFacts::new(
                Arc::clone(&self.store),
                loaded.head,
                self.store_timeouts,
            ),
            admission: admission.fact,
            line_terminals: loaded.line_terminals,
            inspection,
        })
    }
}

impl DurableGenesisIdentities {
    pub(in crate::runtime) fn new(operation_id: &str) -> Result<Self, AgentError> {
        Ok(Self {
            session_id: SessionId::try_from(session_operation_uuid(operation_id, b"session")?)
                .map_err(|error| AgentError::from_identity(&error))?,
            branch_id: BranchId::try_from(session_operation_uuid(operation_id, b"branch")?)
                .map_err(|error| AgentError::from_identity(&error))?,
            run_id: RunId::try_from(session_operation_uuid(operation_id, b"create-run")?)
                .map_err(|error| AgentError::from_identity(&error))?,
            checkpoint_id: CheckpointId::try_from(session_operation_uuid(
                operation_id,
                b"genesis-checkpoint",
            )?)
            .map_err(|error| AgentError::from_identity(&error))?,
        })
    }
}

pub(in crate::runtime) fn lowercase_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

pub(super) fn prepare_durable_genesis(
    builder: &AgentBuilder,
    identities: DurableGenesisIdentities,
    admission: SealedRuntimeAdmission,
    durability: RuntimeDurability,
    history: CanonicalHistory,
) -> Result<DriverState, AgentError> {
    let environment = run_environment(
        builder.workspace.as_ref(),
        identities.run_id,
        builder.host_process_options.clone(),
        builder.job_config,
        builder.runner_backend.as_ref(),
    )?;
    let tools = ToolRuntime::new(
        builder.tools.clone(),
        Arc::new(environment),
        Arc::clone(&builder.policy),
    );
    let (harness_plan, request_policy, instructions, exposure) =
        resolve_construction_harness_plan(builder, &tools)?;
    let stable_prefix = stable_prefix_from_effective_configuration(
        &builder.provider_configuration,
        &request_policy,
        instructions,
        &exposure,
        &harness_plan,
    )?;
    let presentation = construction_tool_presentation(builder, exposure)?;
    let stable_prefix = presentation.request_prefix(stable_prefix)?;
    initial_memory_checkpoint(
        identities.session_id,
        identities.branch_id,
        identities.checkpoint_id,
        (plakous_model::LineId::started_by(identities.branch_id), 1),
        &stable_prefix,
        &harness_plan,
        &builder.provider_configuration,
        builder.model.as_ref(),
        &tools,
        &presentation,
        builder.workspace.as_ref(),
        admission.fact.observed_at(),
        Some(admission.fact),
        durability,
        history,
        builder.initial_named_state.clone(),
        crate::manifest::JobLedger::new(builder.job_counter_seed, Vec::new())
            .map_err(runtime_manifest_error)?,
    )
}
