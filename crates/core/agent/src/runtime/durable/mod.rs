//! Durable session storage and private recovery publication state.

use crate::runtime::compaction::DurableCompactionRequestRecord;
use crate::runtime::{Agent, AgentBuilder, OperationId, RecoveredTurnHandle, StoreTimeouts};
use crate::{
    AgentError, AgentErrorKind, CheckpointId, CommandId, ModelRouteBinding,
    ReconstructiveComponent, RowStore, RuntimeDurability, RuntimeLifecycle, RuntimeOperationLedger,
    SessionWorkflowId, ToolBindings,
};
use plakous_model::{
    BranchId, CanonicalHistory, CompiledProviderConfiguration, ConversationItem, Digest,
    EffectiveProviderConfigurationId, HistorySegment, ModelId, PreparedCallRecord, RunId,
    SelectedProviderConfigurationId, SessionId, StableRequestPrefix, TurnId,
};
use plakous_tools::{ToolExecutorId, ToolOutcome};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
pub(in crate::runtime) mod branch;
pub(in crate::runtime) mod effect_recovery;
pub(super) mod session;
pub(in crate::runtime) mod turn_recovery;
pub(in crate::runtime) mod workflow_closure;

/// Creates and opens durable sessions over one row store.
///
/// Fresh authority comes from the selected model and builder-owned plan,
/// tools, workspace and policy, never a historical [`crate::RevalidationFact`].
pub struct DurableSessionRuntime {
    store: Arc<dyn RowStore>,
    durability: RuntimeDurability,
    store_timeouts: StoreTimeouts,
}
impl DurableSessionRuntime {
    /// Creates the runtime over one row store with the default deadlines.
    #[doc(hidden)]
    pub fn current(
        store: Arc<dyn RowStore>,
        durability: RuntimeDurability,
    ) -> Result<Self, AgentError> {
        Ok(Self {
            store,
            durability,
            store_timeouts: StoreTimeouts::default(),
        })
    }

    /// Uses a handle of the same backend with its own storage-wait interrupt.
    #[doc(hidden)]
    #[must_use]
    pub fn with_store(&self, store: Arc<dyn RowStore>) -> Self {
        Self {
            store,
            durability: self.durability,
            store_timeouts: self.store_timeouts,
        }
    }

    /// Replaces the per-operation and joined-cleanup store deadlines.
    ///
    /// # Errors
    ///
    /// Returns invalid input for zero or unreasonably large deadlines.
    #[doc(hidden)]
    pub fn with_store_timeouts(
        mut self,
        operation: Duration,
        cleanup: Duration,
    ) -> Result<Self, AgentError> {
        if operation.is_zero()
            || cleanup.is_zero()
            || operation > Duration::from_secs(3_600)
            || cleanup > Duration::from_secs(3_600)
        {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "session store deadlines must be nonzero and bounded",
            ));
        }
        self.store_timeouts = StoreTimeouts { operation, cleanup };
        Ok(self)
    }
}

impl fmt::Debug for DurableSessionRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DurableSessionRuntime")
            .field("store", &"<semantic session store>")
            .field("durability", &self.durability)
            .field("store_timeouts", &self.store_timeouts)
            .finish_non_exhaustive()
    }
}

pub(in crate::runtime) mod bootstrap;

#[cfg(test)]
pub(in crate::runtime) mod tests;

/// Exact semantic address accepted by the high-level durable runtime seam.
#[allow(
    clippy::struct_field_names,
    reason = "the exact topology address deliberately preserves each opaque identity's full role"
)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DurableSessionAddress {
    pub(in crate::runtime) session_id: SessionId,
    pub(in crate::runtime) branch_id: BranchId,
    pub(in crate::runtime) checkpoint_id: CheckpointId,
}

/// Whether an exact open of a checkpoint would construct its runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DurableOpenVerification {
    /// The checkpoint is quiescent and this build reconstructs it exactly.
    Opens,
    /// The checkpoint holds unsettled work; only an owning open settles it.
    UnsettledWork,
}

/// Honest result of opening an exact runtime checkpoint.
pub enum DurableRuntimeOpen {
    /// A certified quiescent checkpoint was attached to the one private driver.
    Opened(Agent),
    /// A certified pre-dispatch decision barrier was attached without replay.
    RestoredWorking {
        /// Existing session runtime; no new root was admitted.
        agent: Agent,
        /// Opaque capability for the one original admitted turn.
        turn: RecoveredTurnHandle,
    },
    /// Persisted work needs a closed recovery implementation unavailable here.
    RecoveryRequired {
        /// Exact unchanged recovery-only checkpoint address.
        address: DurableSessionAddress,
        /// Retry delay when waiting could allow an open to succeed.
        retry_after_seconds: Option<u64>,
    },
}

/// Exact caller-authorized finalization of one Working effect without re-execution.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct DurableEffectEvidenceRecoveryRequest {
    operation_id: String,
    source: DurableSessionAddress,
    recovery_operation: u64,
    claim_digest: Option<Digest>,
    dispatched: bool,
    executor: ToolExecutorId,
    outcome: ToolOutcome,
}

/// Receipt-first outcome of topology-blind effect-evidence recovery.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DurableEffectEvidenceRecoveryOutcome {
    /// The exact effect was finalized, or an identical retry found that receipt.
    Finalized {
        /// Exact unchanged `RecoveryRequired` source.
        source: DurableSessionAddress,
        /// Exact committed successor that holds the finalized effect.
        target: DurableSessionAddress,
    },
    /// The named checkpoint is quiescent and required no effect finalization.
    NotRequired(DurableSessionAddress),
    /// Evidence conflicted or the effect remains recovery-only; no new identity was minted.
    RecoveryRequired(DurableSessionAddress),
}

/// High-level result of one exact quiescent new-branch workflow.
#[doc(hidden)]
pub enum DurableRuntimeBranchOutcome {
    /// One exact target checkpoint was already present or atomically published.
    Published(Box<DurableBranchPublication>),
    /// The exact source is recovery-only and no target was created.
    RecoveryRequired {
        /// Exact unchanged recovery-only source.
        address: DurableSessionAddress,
    },
    /// A head-advancing rebind was refused before publication: the
    /// source's ledger has job rows without terminal evidence and the target
    /// builder installs no `JobHost` to take the processes over.
    RunningJobsWithoutJobHost {
        /// Source job rows without terminal evidence.
        running: usize,
    },
}

/// Exact high-level publication facts returned above the semantic store.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct DurableBranchPublication {
    source: DurableSessionAddress,
    target: DurableSessionAddress,
    binding: ModelRouteBinding,
    feed_seq: Option<crate::feed::FeedSeq>,
}

pub(in crate::runtime) struct DurableRebindRequest {
    target: DurableTargetSelectors,
    builder: AgentBuilder,
    /// The target starts a new line (a fork onto the new binding) instead of
    /// becoming the source line's next head.
    new_line: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum DurableRebindToolTransition {
    PreserveExact,
    RecompileForTarget,
}

pub(in crate::runtime) enum DurableBranchRequest {
    OrdinaryFork,
    /// A fork that recompiles from a builder for the source's own binding: an
    /// ordinary fork when nothing changed, a rebind onto that target otherwise.
    RecompilingFork(Box<AgentBuilder>),
    Rebind(Box<DurableRebindRequest>),
}

#[derive(Clone, Eq, PartialEq)]
pub(in crate::runtime) struct DurableTargetSelectors {
    protocol: plakous_model::ProtocolId,
    route: plakous_model::RouteId,
    model: ModelId,
    selected_provider_configuration: SelectedProviderConfigurationId,
    effective_provider_configuration: EffectiveProviderConfigurationId,
    account_binding: Digest,
    tool_transition: DurableRebindToolTransition,
}

#[allow(
    clippy::struct_field_names,
    reason = "genesis derives four distinct opaque identity types from one operation"
)]
#[derive(Clone, Copy)]
pub(in crate::runtime) struct DurableGenesisIdentities {
    session_id: SessionId,
    branch_id: BranchId,
    run_id: RunId,
    checkpoint_id: CheckpointId,
}

#[derive(Clone, Copy)]
pub(in crate::runtime) struct DurableEffectEvidenceIdentity {
    source: DurableSessionAddress,
    recovery_operation: u64,
    workflow: Digest,
    evidence_checkpoint: CheckpointId,
}

pub(in crate::runtime) enum EffectEvidencePreparation {
    NotRequired,
    Conflict,
    Publish {
        history: CanonicalHistory,
        ledger: RuntimeOperationLedger,
        lifecycle: RuntimeLifecycle,
    },
}

#[derive(Clone, Copy)]
pub(in crate::runtime) struct DurableBranchRequestIdentity {
    workflow_id: SessionWorkflowId,
    target_branch: BranchId,
    target_session: SessionId,
}

#[derive(Clone, Copy)]
pub(in crate::runtime) struct DurableBranchMaterial {
    checkpoint_id: CheckpointId,
    context_entropy: [u8; 32],
}

pub(in crate::runtime) struct PreparedRebindTarget {
    harness: ReconstructiveComponent,
    provider_configuration: CompiledProviderConfiguration,
    stable_prefix: StableRequestPrefix,
    binding: ModelRouteBinding,
    tools: ToolBindings,
}

/// One working root turn a newly opened owner may abandon.
///
/// Either the turn's own command is still dispatched (its process was lost
/// before it delivered a result) or it is already finalized as
/// recovery-required (a live owner fenced it and delivered that result). Every
/// other outstanding obligation is one this fold knows how to close without
/// acting on it: a provider attempt, a tool effect, a joined process session,
/// or a compaction whose response was never applied. A pending effect decision
/// or hosted continuation is restorable instead.
pub(in crate::runtime) struct AbandonedTurnRecoveryFold {
    pub(in crate::runtime) turn_id: TurnId,
    pub(in crate::runtime) command_id: CommandId,
    pub(in crate::runtime) root_operation: OperationId,
    /// Attempts whose outcome nobody observed. Closed as unknown.
    pub(in crate::runtime) provider_operations: Vec<OperationId>,
    /// Completed records waiting only for finalization. Their existing evidence
    /// is preserved, never replaced with an unknown outcome.
    pub(in crate::runtime) settled_operations: Vec<OperationId>,
    /// Completed effects whose raw outcome was not promoted into model history.
    /// Finalize their exact evidence, but retain the `RunningTool` warning.
    pub(in crate::runtime) uncommitted_effect_operations: Vec<OperationId>,
    /// Tool effects that were in flight. Closed as unknown, because the command
    /// may have run to completion and changed the workspace.
    ///
    /// `Prepared` and `Claimed` belong here as much as `Dispatched` does: the
    /// ledger's contract is that the absence of a later state proves nothing,
    /// so neither is evidence that the command did not start.
    pub(in crate::runtime) effect_operations: Vec<OperationId>,
    /// Tool effects that exact evidence proves never started.
    ///
    /// The one effect state that is proof rather than silence. These are
    /// finalized with the evidence they already carry, and they do not make the
    /// turn's note claim that anything may have run, because nothing did.
    pub(in crate::runtime) unrun_effect_operations: Vec<OperationId>,
    /// Joined process sessions whose teardown was never proven. The orphan is
    /// not signalled: no process identity is stored to signal.
    pub(in crate::runtime) process_operations: Vec<OperationId>,
    /// One compaction and its provider attempt whose response was never
    /// applied. Closed without redispatch.
    pub(in crate::runtime) compaction_operations: Vec<OperationId>,
    /// Whether the root command still awaits its terminal result.
    pub(in crate::runtime) root: AbandonedRoot,
    pub(in crate::runtime) tool_round_completed: bool,
    /// The promoted server-pause baton this closure finalizes, when a
    /// closing open closed one (§5.5).
    pub(in crate::runtime) closed_continuation: Option<OperationId>,
    /// The cause the open's caller asserted for an effect-decision barrier
    /// it closed (§5.5); `None` derives the cause from `root`.
    pub(in crate::runtime) barrier_cause: Option<crate::runtime::AbandonmentCause>,
}

/// The root command's state when its turn is abandoned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum AbandonedRoot {
    /// Accepted but not dispatched: close with proven-not-dispatched evidence.
    Prepared,
    /// Dispatched with no delivered result: the publisher finalizes it as
    /// cancelled, which is the turn's one terminal result.
    Dispatched,
    /// Already finalized as recovery-required. That result was delivered, so
    /// the publisher leaves the root untouched and writes no second one.
    AlreadyTerminal,
}

pub(in crate::runtime) struct LocalTerminalRecoveryFold {
    synthesized: Option<(OperationId, ReconstructiveComponent)>,
    turn_id: TurnId,
    pub(in crate::runtime) command_id: CommandId,
    operations: Vec<OperationId>,
    output: Vec<ConversationItem>,
    /// The finish row of a `FailTurn` decision whose prompt was withheld.
    withhold_prompt: bool,
    /// The note a failed finish row appends, as the live terminal commit does.
    tail: Option<HistorySegment>,
    provider_state: Option<plakous_model::ProviderState>,
}

/// What a checkpoint's ledger holds for one compaction workflow identity.
///
/// The ladder has a paid rung and an offline one. A paid compaction carries a
/// provider attempt and a prepared call that recovery can resolve; the placeholder
/// rung carries neither, because it never dispatches and is finalized in the
/// same commit that publishes its successor.
pub(in crate::runtime) enum DecodedCompactionWorkflow {
    Paid(Box<DurableCompactionOperations>),
    OfflinePlaceholders {
        compaction: OperationId,
        /// True when the ledger already shows it finalized, which is the only
        /// state the rung can publish.
        resolved: bool,
    },
}

pub(in crate::runtime) struct DurableCompactionOperations {
    pub(in crate::runtime) compaction: OperationId,
    pub(in crate::runtime) provider: OperationId,
    pub(in crate::runtime) request: DurableCompactionRequestRecord,
    pub(in crate::runtime) prepared: PreparedCallRecord,
}
