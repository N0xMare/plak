//! A full, settled operation prefix behind a real outcome-unknown child turn.

use std::{error::Error, path::Path};

use plakous::model::{AttemptId, CallId, CheckpointId, ModelOperationRoot, TurnId};
use plakous::sessions::SessionLocator;
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{
    CallIntent, CallKind, CallOutcome, CallPhase, CallPhaseRow, CommandRow, Commit, RowDelta,
    RowStore,
};
use plakous_agent::internal::{
    DriverState, DurableOperationKind, DurableOperationState as State,
    DurableOperationTransition as Transition, FeedHeadKind, ReconstructiveComponent,
    RuntimeComponentKind,
};
use uuid::Uuid;

const LEDGER_LIMIT: usize = 4096;

/// Fills a fixture turn's ledger with finalized effects through the real store.
///
/// The turn's existing unresolved obligations and terminal remain unchanged.
/// This operates only on a test-owned database, never an operator session.
///
/// # Errors
/// Returns fixture construction, commit or validation failures.
pub async fn seed_saturated_operation_ledger(
    database: &Path,
    source: SessionLocator,
    turn_id: TurnId,
) -> Result<SessionLocator, Box<dyn Error + Send + Sync>> {
    let store = SqliteRowStore::open(database, MemoryStoreLimits::default())?;
    let loaded = store.open(source.session_id()).await?;
    let root = ModelOperationRoot::Turn(turn_id);
    if loaded.session.branch != source.branch_id()
        || loaded.session.head.checkpoint != source.checkpoint_id()
        || loaded.open_root.as_ref().map(|open| open.root.root) != Some(root)
    {
        return Err("saturation requires the exact open fixture turn".into());
    }
    let prior = DriverState::from_rows(&loaded)?;
    let count = prior.ledger().operations().len();
    let first = prior.ledger().next_op();
    let next_op = first
        .checked_add(u64::try_from(LEDGER_LIMIT - count)?)
        .ok_or("operation id exhausted")?;
    let checkpoint = || CheckpointId::try_from(Uuid::new_v4());
    let id = checkpoint()?;
    let evidence = ReconstructiveComponent::new(
        RuntimeComponentKind::Operation,
        1,
        b"settled fixture effect".as_slice(),
    )?;
    let attempt_id = AttemptId::try_from(Uuid::new_v4())?;
    let mut rows = Vec::new();
    for op in first..next_op {
        let call_id = CallId::try_from(Uuid::new_v4())?;
        let kind = DurableOperationKind::Effect {
            turn_id,
            attempt_id,
            call_id,
            source_index: 0,
        };
        let intent = CallIntent {
            attempt: attempt_id,
            call: call_id,
            source_index: Some(0),
            kind: CallKind::Effect,
            mutating: false,
            parent: None,
        };
        let prepared = Transition::new(checkpoint()?, State::Prepared);
        let dispatched = Transition::new(checkpoint()?, State::Dispatched);
        let completed = Transition::new(checkpoint()?, State::Completed(evidence.clone()));
        for (phase, body) in [
            (
                CallPhase::Prepared(intent),
                serde_json::to_vec(&(kind, &evidence, prepared))?,
            ),
            (CallPhase::Dispatched, serde_json::to_vec(&dispatched)?),
            (
                CallPhase::Settled(CallOutcome::Completed),
                serde_json::to_vec(&completed)?,
            ),
        ] {
            rows.push(RowDelta::Call(CallPhaseRow {
                op,
                root,
                phase,
                body: Some(body),
            }));
        }
        // Settlement and folding into history are separate durable facts.
        rows.push(RowDelta::Command(CommandRow {
            command: CommandRow::progress_key(op),
            op: Some(op),
            record: serde_json::to_vec(&serde_json::json!({"Fold": [root, id]}))?,
        }));
    }
    store
        .commit(Commit {
            session: source.session_id(),
            expected: loaded.session.head,
            id,
            head_kind: FeedHeadKind::Working,
            next_op,
            rows,
            facts: Vec::new(),
        })
        .await?;
    let reopened = DriverState::from_rows(&store.open(source.session_id()).await?)?;
    if reopened.ledger().operations().len() != LEDGER_LIMIT
        || reopened.lifecycle() != prior.lifecycle()
    {
        return Err("saturation changed the open turn or missed the ledger limit".into());
    }
    Ok(SessionLocator::new(
        source.session_id(),
        source.branch_id(),
        id,
    ))
}
