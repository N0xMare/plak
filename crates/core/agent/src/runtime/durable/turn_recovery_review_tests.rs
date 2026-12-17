//! Review pins for the root-only and uncommitted ordinary-effect cuts.

#[path = "turn_recovery/provider_attempt_tests.rs"]
mod provider_attempt_tests;

use super::*;
use crate::runtime::checkpoint::identity::{CheckpointCommitFacts, checkpoint_commit_identity};
use crate::{RuntimeCanonicalState, RuntimeManifest};
use plakous_model::CanonicalHistory;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(in crate::runtime::durable) fn checkpoint_with_review_state(
    source: &RuntimeCheckpoint,
    records: Vec<DurableOperationRecord>,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<RuntimeCheckpoint> {
    checkpoint_with_review_commands(
        source,
        source
            .manifest()
            .ledger()
            .commands()
            .into_iter()
            .cloned()
            .collect(),
        records,
        history,
        reverse_obligations,
    )
}

pub(super) fn checkpoint_with_review_commands(
    source: &RuntimeCheckpoint,
    commands: Vec<DurableCommandRecord>,
    records: Vec<DurableOperationRecord>,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<RuntimeCheckpoint> {
    let ledger = RuntimeOperationLedger::new(commands, records)?;
    checkpoint_with_review_ledger(source, ledger, history, reverse_obligations)
}

fn checkpoint_with_review_ledger(
    source: &RuntimeCheckpoint,
    ledger: RuntimeOperationLedger,
    history: CanonicalHistory,
    reverse_obligations: bool,
) -> TestResult<RuntimeCheckpoint> {
    let prior = source.manifest();
    let RuntimeLifecycle::Working { root, .. } = prior.lifecycle() else {
        return Err("working root".into());
    };
    let RuntimeWorkingRoot::Turn { turn_id, .. } = root else {
        return Err("turn root".into());
    };
    let mut lifecycle = working_lifecycle(*turn_id, &ledger)?;
    if let RuntimeLifecycle::Working {
        root: working_root, ..
    } = &mut lifecycle
    {
        *working_root = *root;
    }
    if reverse_obligations {
        let RuntimeLifecycle::Working { obligations, .. } = &mut lifecycle else {
            return Err("working obligations".into());
        };
        obligations.reverse();
    }
    let canonical = RuntimeCanonicalState::new(
        prior.canonical().stable_prefix().clone(),
        history,
        prior.canonical().working().clone(),
        prior.canonical().context().clone(),
    )?;
    let mut topology = prior.topology();
    topology.commit_identity = checkpoint_commit_identity(CheckpointCommitFacts {
        checkpoint_id: topology.checkpoint_id,
        parent_checkpoint_id: topology.parent_checkpoint_id.ok_or("parent")?,
        branch_revision: topology.branch_revision,
        lifecycle: &lifecycle,
        history_identity: canonical.history().identity(),
        ledger: &ledger,
        context_identity: canonical.context().identity(),
        named_state: prior.named_state(),
        family_artifact: prior.family_artifact(),
    })?;
    Ok(RuntimeCheckpoint::new(RuntimeManifest::new(
        prior.provenance().clone(),
        topology,
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        canonical,
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        prior.family_artifact().cloned(),
        prior.interpreter_observation().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?)?)
}
