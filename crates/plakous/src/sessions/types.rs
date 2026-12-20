//! Typed session requests, outcomes and read-only reports.

use super::{
    AgentSessionsError, CompactionSummary, ContextStatus, Digest, DriverState,
    EffectiveProviderConfigurationId, FromStr, ModelId, OpenedSession, ProtocolId,
    RecoveredTurnHandle, RouteId, RuntimeLifecycle, SelectedProviderConfigurationId, SessionId,
    SessionRuntimeBinding, ToolExecutorId, ToolOutcome, fmt,
};
use plakous_agent::UserInput;
mod binding;
mod compaction;
mod identity;
mod lifecycle;
mod recovery;

use plakous_agent::internal::FeedSeq;

/// Caller-stable identity for one complete session workflow.
#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SessionOperationId(String);

pub use plakous_agent::internal::{
    RecoveryAction as SessionRecoveryAction, SessionLocator,
    WorkingRecoveryPhase as SessionRecoveryPhase,
};

/// Request to atomically create and attach one durable session.
#[derive(Debug)]
pub struct CreateSessionRequest {
    pub(super) operation_id: SessionOperationId,
    pub(super) runtime: SessionRuntimeBinding,
    pub(super) history: Option<super::PortableSessionHistory>,
    pub(super) line: Option<String>,
}

impl CreateSessionRequest {
    /// Records where an imported history came from on the new line it
    /// starts: 1 to 256 bytes of single-line provenance text, which names
    /// nothing this store resolves. Invalid text is refused at create.
    #[must_use]
    pub fn with_line_provenance(mut self, provenance: impl Into<String>) -> Self {
        self.line = Some(provenance.into());
        self
    }

    /// Seeds the new session with a carried conversation instead of an empty
    /// one. Its provider replay material is kept only when `runtime` binds the
    /// account and model it was produced under; see
    /// [`super::PortableSessionHistory::retains_replay_for`]. Its validated
    /// named state is seeded atomically with the conversation.
    #[must_use]
    pub fn with_history(mut self, history: super::PortableSessionHistory) -> Self {
        self.history = Some(history);
        self
    }
}

/// Request to open one exact historical branch head.
#[derive(Debug)]
pub struct OpenSessionRequest {
    pub(super) operation_id: SessionOperationId,
    pub(super) locator: SessionLocator,
    pub(super) runtime: SessionRuntimeBinding,
}

/// Original claim/dispatch evidence for one Working effect recovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionEffectEvidence {
    pub(super) claim_digest: Option<Digest>,
    pub(super) dispatched: bool,
}

/// Topology-blind request to finalize one Working effect from executor evidence.
pub struct RecoverEffectEvidenceRequest {
    pub(super) operation_id: SessionOperationId,
    pub(super) locator: SessionLocator,
    pub(super) recovery_operation: u64,
    pub(super) evidence: SessionEffectEvidence,
    pub(super) executor: ToolExecutorId,
    pub(super) outcome: ToolOutcome,
}

/// Result of topology-blind effect-evidence recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RecoverEffectEvidenceOutcome {
    /// The named source is already quiescent and required no effect finalization.
    NotRequired {
        /// Exact caller operation identity.
        operation_id: SessionOperationId,
        /// Exact unchanged source.
        source: SessionLocator,
    },
    /// The exact effect was finalized without re-execution, or an identical retry
    /// returned that first committed target.
    Finalized {
        /// Exact caller operation identity.
        operation_id: SessionOperationId,
        /// Exact unchanged recovery-only source.
        source: SessionLocator,
        /// Exact successor that holds the finalized effect.
        target: SessionLocator,
    },
    /// Evidence conflicted or the effect remains recovery-only; no new identity
    /// was minted and the caller turn stays `RecoveryRequired`.
    RecoveryRequired {
        /// Exact caller operation identity.
        operation_id: SessionOperationId,
        /// Persisted recovery-only authority.
        recovery: RecoveryRequiredReport,
    },
}

/// Read-only context query shape.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum ContextQuery {
    /// Measure the current exact model-input projection.
    Current,
    /// Measure the exact candidate projection with one uncommitted user
    /// message, its images included.
    WithPendingUserInput(UserInput),
}

/// Caller-identified context-status request.
#[derive(Clone, Eq, PartialEq)]
pub struct ContextStatusRequest {
    pub(super) operation_id: SessionOperationId,
    pub(super) locator: SessionLocator,
    pub(super) query: ContextQuery,
}

/// Product-owned reason for asking Plakous to consider compaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CompactReason {
    /// Explicit operator request.
    Manual,
    /// Product scheduling policy observed context pressure.
    Scheduled,
}

/// Safe-boundary compaction request. It intentionally carries no summary, cut,
/// token count, model override, or artifact policy.
#[derive(Debug)]
pub struct CompactSessionRequest {
    pub(super) operation_id: SessionOperationId,
    pub(super) locator: SessionLocator,
    pub(super) reason: CompactReason,
    pub(super) qualification: ContextQuery,
    pub(super) runtime: SessionRuntimeBinding,
}

/// The non-secret binding selectors a [`SessionRuntimeBinding`] derives:
/// protocol, route, model, provider configuration identities and account.
///
/// This value is not revalidation authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTargetBinding {
    pub(super) protocol: ProtocolId,
    pub(super) route: RouteId,
    pub(super) model: ModelId,
    pub(super) selected_provider_configuration: SelectedProviderConfigurationId,
    pub(super) effective_provider_configuration: EffectiveProviderConfigurationId,
    pub(super) account_binding: Digest,
}

/// Exact historical model, route and account binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionBindingReport {
    identity: Digest,
    selected_provider_configuration: SelectedProviderConfigurationId,
    effective_provider_configuration: EffectiveProviderConfigurationId,
    pub(super) protocol: ProtocolId,
}

impl SessionBindingReport {
    pub(super) fn from_checkpoint(checkpoint: &DriverState) -> Result<Self, AgentSessionsError> {
        let configuration = checkpoint.provider_configuration();
        Ok(Self {
            selected_provider_configuration: configuration.selected_identity(),
            effective_provider_configuration: configuration.effective_identity(),
            identity: checkpoint.binding().route_binding_identity().map_err(|_| {
                AgentSessionsError::new(
                    AgentSessionsErrorKind::Integrity,
                    "invalid session binding",
                )
            })?,
            protocol: checkpoint.binding().protocol().clone(),
        })
    }
}

/// One exact unresolved operation report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryObligationReport {
    pub(super) operation_id: u64,
    pub(super) action: SessionRecoveryAction,
}

/// Exact recovery-only opening report. It never carries an ordinary `Agent`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryRequiredReport {
    pub(super) locator: SessionLocator,
    pub(super) phase: SessionRecoveryPhase,
    pub(super) obligations: Vec<RecoveryObligationReport>,
}

impl RecoveryRequiredReport {
    pub(super) fn from_checkpoint(
        locator: SessionLocator,
        checkpoint: &DriverState,
    ) -> Option<Self> {
        let lifecycle = checkpoint.lifecycle();
        let RuntimeLifecycle::Working {
            recovery_phase,
            obligations,
            ..
        } = lifecycle
        else {
            return None;
        };
        let obligations = obligations
            .iter()
            .map(|obligation| RecoveryObligationReport {
                operation_id: obligation.operation_id(),
                action: obligation.action(),
            })
            .collect();
        Some(Self {
            locator,
            phase: *recovery_phase,
            obligations,
        })
    }
}

/// Exact missing authority which prevents a workflow from pretending success.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SessionWorkflowUnavailable {
    /// The driver cannot yet build and measure an exact candidate projection.
    ContextStatus,
    /// The private driver has no versioned no-tools compaction command.
    Compaction,
}

/// Typed result of durable session creation.
#[derive(Debug)]
#[non_exhaustive]
pub enum CreateSessionOutcome {
    /// A durable agent was created and attached.
    Created {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Created runtime.
        session: OpenedSession,
    },
}

/// Typed result of exact open.
#[derive(Debug)]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "the success variant transfers the sole live driver capability without another allocation"
)]
pub enum OpenSessionOutcome {
    /// A certified quiescent runtime was attached.
    Opened {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Attached runtime.
        session: OpenedSession,
    },
    /// One original admitted turn was restored at its exact decision barrier.
    RestoredWorking {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Attached runtime; it admits no replacement for the active root.
        session: OpenedSession,
        /// Opaque control/result authority for the original turn.
        turn: RecoveredTurnHandle,
    },
    /// The selected checkpoint is recovery-only and carries no `Agent`.
    RecoveryRequired {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Persisted recovery-only authority.
        recovery: RecoveryRequiredReport,
        /// Delay before a retry may help, or `None` when waiting will not help.
        retry_after_seconds: Option<u64>,
    },
}

/// Checkpoint-bound context report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionContextStatus {
    pub(super) operation_id: SessionOperationId,
    pub(super) locator: SessionLocator,
    pub(super) kind: SessionContextStatusKind,
}

/// Exact/bounded model context status or a typed refusal.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SessionContextStatusKind {
    /// Descriptor-bound complete-projection status.
    Available(Box<ContextStatus>),
    /// Working state blocks an idle projection query.
    RecoveryRequired(RecoveryRequiredReport),
    /// No certified driver-owned measurement was available.
    Unavailable(SessionWorkflowUnavailable),
}

/// Compaction disposition. No variant accepts caller summary or cut authority.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CompactSessionOutcome {
    /// One complete successor checkpoint was atomically published.
    Compacted {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged semantic source.
        source: SessionLocator,
        /// Exact quiescent successor.
        target: SessionLocator,
        /// What the committed compaction did, when the successor records it.
        summary: Option<CompactionSummary>,
        /// Sequence of the feed record that published the successor; `None`
        /// for an outcome recovered from the workflow receipt.
        feed_seq: Option<FeedSeq>,
    },
    /// The exact projection already satisfies the target policy.
    NotNeeded {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged source.
        source: SessionLocator,
    },
    /// No complete eligible semantic range exists.
    NoEligibleRange {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged source.
        source: SessionLocator,
    },
    /// Paid work completed definitively without publishing a summary.
    Failed {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged semantic source.
        source: SessionLocator,
        /// Quiescent failure descendant.
        target: SessionLocator,
        /// Redacted operator diagnostic when the live failure is still in hand.
        diagnostic: Option<String>,
    },
    /// The exact prior ambiguous operation was deliberately abandoned.
    Abandoned {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged semantic source.
        source: SessionLocator,
        /// Quiescent abandonment descendant.
        target: SessionLocator,
    },
    /// The checkpoint remains recovery-only.
    RecoveryRequired {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Persisted recovery-only authority.
        recovery: RecoveryRequiredReport,
        /// Redacted operator diagnostic when the live failure is still in hand.
        diagnostic: Option<String>,
    },
    /// This invocation was refused before admission: no model call or commit
    /// occurred. A lost reply instead returns
    /// [`AgentSessionsErrorKind::OutcomeUnknown`].
    Unavailable {
        /// Exact caller workflow identity.
        operation_id: SessionOperationId,
        /// Exact unchanged source.
        source: SessionLocator,
        /// Missing authority.
        reason: SessionWorkflowUnavailable,
    },
}

/// Stable category for a high-level session workflow failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AgentSessionsErrorKind {
    /// Unconsumed process rows do not yet have durable terminal evidence.
    UnsettledProcesses,
    /// A public identity or locator was invalid.
    InvalidInput,
    /// The compaction endpoint refused admission because it is busy.
    Busy,
    /// The selected branch or checkpoint does not exist.
    NotFound,
    /// The selected checkpoint was superseded history that retention has
    /// reclaimed; the session continues from its current head.
    Pruned,
    /// The locator is no longer the branch head.
    StaleLocator,
    /// A stable operation identity was reused for different exact content.
    IdentityConflict,
    /// Session ownership or optimistic concurrency was lost.
    Ownership,
    /// A workflow reply was lost or its admitted outcome is unknown. A model
    /// call or commit may have occurred; the change feed remains authoritative.
    OutcomeUnknown,
    /// A retention bound of the store has no room for this write; deleting
    /// sessions frees it. [`AgentSessionsError::storage_pressure`] carries the
    /// bound, usage, threshold, limit and admission class.
    ///
    /// [`AgentSessionsError::storage_pressure`]: super::AgentSessionsError::storage_pressure
    StoragePressure,
    /// Physical storage is exhausted, independently of retention limits.
    StorageFull,
    /// Another connection held the store past its busy timeout, or its
    /// request queue was full. Nothing was written; the same request may
    /// succeed when retried.
    StorageBusy,
    /// The store is unavailable or shutting down, or the runtime refused the
    /// request under backpressure.
    StorageUnavailable,
    /// The store path itself is refused: a component of it is a symbolic link,
    /// or the database is not a private regular file. Retrying never helps; the
    /// message names the path and the remedy.
    UnsafeStorePath,
    /// Stored session state is corrupt or does not match the requested workflow.
    Integrity,
    /// The session or store was written by an incompatible build: it does not
    /// decode, or this build reconstructs different semantics from it. Start a
    /// new session.
    IncompatibleBuild,
    /// Current external authority did not revalidate.
    Revalidation,
    /// Internal release-owned workflow configuration is invalid.
    Internal,
}

/// Redaction-safe acknowledgement of one exact session archive transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveSessionReport {
    session_id: SessionId,
    previous_revision: u64,
    archived_revision: u64,
}

impl ArchiveSessionReport {
    pub(super) fn from_receipt(receipt: plakous_agent::internal::ArchiveReceipt) -> Self {
        Self {
            session_id: receipt.session().session_id(),
            previous_revision: receipt.previous().revision().get(),
            archived_revision: receipt.session().revision().get(),
        }
    }
}

/// Outcome of reclaiming one session's superseded checkpoint history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PruneHistoryOutcome {
    /// The head was quiescent; the report says what was reclaimed, which is
    /// zero when nothing was superseded.
    Pruned(PruneHistoryReport),
    /// The head is an unfinished turn; recover it first, since recovery may
    /// still read older checkpoints.
    RecoveryRequired,
}

/// Redaction-safe account of one history prune.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PruneHistoryReport {
    locator: SessionLocator,
    pruned_rows: u64,
}

impl PruneHistoryReport {
    pub(super) fn from_receipt(
        locator: SessionLocator,
        receipt: plakous_agent::internal::rows::PruneReceipt,
    ) -> Self {
        Self {
            locator,
            pruned_rows: receipt
                .items
                .saturating_add(receipt.calls)
                .saturating_add(receipt.attempts),
        }
    }

    /// Returns the unchanged head the prune ran at.
    #[must_use]
    pub const fn locator(self) -> SessionLocator {
        self.locator
    }

    /// Returns the number of removed item parts, call phases and attempt phases.
    #[must_use]
    pub const fn pruned_rows(self) -> u64 {
        self.pruned_rows
    }
}

/// Redaction-safe acknowledgement of one exact semantic session deletion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeleteSessionReport {
    session_id: SessionId,
    archived_revision: u64,
    reclaimed_checkpoints: u64,
}

impl DeleteSessionReport {
    pub(super) fn from_receipt(receipt: plakous_agent::internal::DeleteReceipt) -> Self {
        Self {
            session_id: receipt.request().session_id(),
            archived_revision: receipt.request().expected_revision().get(),
            reclaimed_checkpoints: receipt.reclaimed_checkpoints(),
        }
    }
}

/// Objects physically reclaimed by one explicit deferred-work drain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReclaimReport {
    objects: u64,
    object_bytes: u64,
}
impl ReclaimReport {
    pub(super) fn from_store(report: plakous_agent::internal::StoreReclaimReport) -> Self {
        Self {
            objects: report.objects(),
            object_bytes: report.object_bytes(),
        }
    }
}
