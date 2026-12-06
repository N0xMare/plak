//! Receipt checks shared by the SQLite engine's native and Durable Object
//! stores, and the fork-transition checks of the native store.

#[cfg(not(target_arch = "wasm32"))]
use std::num::NonZeroU64;

#[cfg(not(target_arch = "wasm32"))]
use plakous_agent::internal::{
    BranchRevision, BranchTransitionMode, DigestDomain, ForkBranch, ForkLineage, ForkReceipt,
    RuntimeCheckpoint, RuntimeCheckpointKind, RuntimeContextTransitionKind, RuntimeLifecycle,
    SessionStoreError, StoreInvalidReason, StoredCheckpoint,
};
use plakous_agent::internal::{
    CheckpointObjectRef, CommitCheckpoint, CommittedCheckpoint, CreateReceipt, CreateSession,
    Digest,
};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn validate_fork_semantic_request(
    request: &ForkBranch,
) -> Result<(), SessionStoreError> {
    if request.semantic_request().domain() == DigestDomain::RequestPlan {
        Ok(())
    } else {
        Err(SessionStoreError::Invalid(
            StoreInvalidReason::ForkRequestDigestDomain,
        ))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn validate_branch_manifest_transition(
    source: &RuntimeCheckpoint,
    target: &RuntimeCheckpoint,
    mode: BranchTransitionMode,
) -> Result<(), SessionStoreError> {
    let source_manifest = source.manifest();
    let target_manifest = target.manifest();
    let transition = match mode {
        BranchTransitionMode::OrdinaryFork => RuntimeContextTransitionKind::OrdinaryFork,
        BranchTransitionMode::Rebind => RuntimeContextTransitionKind::Rebind,
    };
    target_manifest
        .canonical()
        .context()
        .validate_branch_transition_from(
            source_manifest.canonical().context(),
            source_manifest.topology().checkpoint_id,
            transition,
        )
        .map_err(|_| {
            SessionStoreError::Invalid(StoreInvalidReason::InvalidBranchContextTransition)
        })?;
    if source_manifest.lifecycle() != &RuntimeLifecycle::Quiescent
        || target_manifest.lifecycle() != &RuntimeLifecycle::Quiescent
        || target_manifest.canonical().history() != source_manifest.canonical().history()
        || target_manifest.canonical().working() != source_manifest.canonical().working()
        || target_manifest.ledger() != source_manifest.ledger()
        || target_manifest.family_artifact().is_some()
        || target_manifest.durability() != source_manifest.durability()
    {
        return Err(SessionStoreError::Invalid(
            StoreInvalidReason::UnauthorizedBranchManifestTransition,
        ));
    }
    let same_configuration = target_manifest.harness_plan_component()
        == source_manifest.harness_plan_component()
        && target_manifest.canonical().stable_prefix()
            == source_manifest.canonical().stable_prefix()
        && target_manifest.binding() == source_manifest.binding()
        && target_manifest.tools() == source_manifest.tools();
    match mode {
        BranchTransitionMode::OrdinaryFork => {
            if !same_configuration || target_manifest.provenance() != source_manifest.provenance() {
                return Err(SessionStoreError::Invalid(
                    StoreInvalidReason::OrdinaryForkChangedSemantics,
                ));
            }
        }
        BranchTransitionMode::Rebind => {
            if same_configuration {
                return Err(SessionStoreError::Invalid(
                    StoreInvalidReason::RebindConfigurationUnchanged,
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn validate_materialized_fork_receipt(
    receipt: &ForkReceipt,
    source: &StoredCheckpoint,
    target: &StoredCheckpoint,
) -> Result<(), SessionStoreError> {
    let operation = receipt.operation();
    let source_checkpoint = source.checkpoint().as_ref();
    let target_checkpoint = target.checkpoint().as_ref();
    let source_topology = source_checkpoint.manifest().topology();
    let target_topology = target_checkpoint.manifest().topology();
    let previous_session = receipt.previous_session();
    let session = receipt.session();
    let expected_lineage = ForkLineage {
        session_id: operation.source().session().session_id(),
        branch_id: operation.source().session().branch_id(),
        checkpoint_id: operation.source().checkpoint().checkpoint_id(),
        branch_revision: operation.source().revision().get(),
    };
    if receipt.source() != operation.source()
        || receipt.target().session() != operation.target()
        || receipt.target().revision() != BranchRevision::INITIAL
        || receipt.target().checkpoint() != operation.checkpoint()
        || receipt.lease().session() != operation.target()
        || receipt.lease().fence() != NonZeroU64::MIN
        || previous_session.session_id() != operation.target().session_id()
        || previous_session.revision() != operation.expected_session_revision()
        || previous_session.revision().checked_next() != Some(session.revision())
        || session.session_id() != previous_session.session_id()
        || session.initial_branch() != previous_session.initial_branch()
        || session.created_at() != previous_session.created_at()
        || session.durability() != previous_session.durability()
        || session.is_archived()
        || previous_session.is_archived()
        || source.reference() != operation.source().checkpoint()
        || target.reference() != operation.checkpoint()
        || target_checkpoint.checkpoint_commit_identity() != operation.checkpoint_commit_identity()
        || source_checkpoint.kind() != RuntimeCheckpointKind::Quiescent
        || target_checkpoint.kind() != RuntimeCheckpointKind::Quiescent
        || source_topology.session_id != operation.source().session().session_id()
        || source_topology.branch_id != operation.source().session().branch_id()
        || source_topology.checkpoint_id != operation.source().checkpoint().checkpoint_id()
        || source_topology.branch_revision != operation.source().revision().get()
        || target_topology.session_id != operation.target().session_id()
        || target_topology.branch_id != operation.target().branch_id()
        || target_topology.checkpoint_id != operation.checkpoint().checkpoint_id()
        || target_topology.parent_checkpoint_id != Some(expected_lineage.checkpoint_id)
        || target_topology.branch_revision != BranchRevision::INITIAL.get()
        || target_topology.fork != Some(expected_lineage)
        || target_topology.lease_fence != receipt.lease().fence().get()
        || source_checkpoint.manifest().durability() != session.durability()
        || target_checkpoint.manifest().durability() != session.durability()
    {
        return Err(SessionStoreError::corrupt());
    }
    validate_branch_manifest_transition(
        source_checkpoint,
        target_checkpoint,
        operation.transition(),
    )
    .map_err(|_| SessionStoreError::corrupt())
}

pub(crate) fn create_matches(
    receipt: &CreateReceipt,
    request: &CreateSession,
    reference: CheckpointObjectRef,
    checkpoint_commit_identity: Digest,
) -> bool {
    let operation = receipt.operation();
    operation.session() == request.session()
        && operation.created_at() == request.created_at()
        && operation.owner() == request.owner()
        && operation.lease_seconds() == request.lease_seconds()
        && operation.initial() == reference
        && operation.checkpoint_commit_identity() == checkpoint_commit_identity
}

pub(crate) fn commit_matches(
    committed: &CommittedCheckpoint,
    request: &CommitCheckpoint,
    reference: CheckpointObjectRef,
    checkpoint_commit_identity: Digest,
) -> bool {
    committed.operation().lease() == request.lease()
        && committed.operation().expected() == request.expected()
        && committed.operation().checkpoint() == reference
        && committed.operation().checkpoint_commit_identity() == checkpoint_commit_identity
}
